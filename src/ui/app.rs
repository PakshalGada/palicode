//! TUI application state, keybindings, layout, and rendering.

use crate::agent::AgentEvent;
use crate::approval::{ApprovalRequest, ApprovalResponse, QuestionAnswer, QuestionRequest};
use crate::config::{ApprovalMode, Config};
use crate::credentials;
use crate::event::{Event, SubagentState};
use crate::provider::Message;
use crate::share::ShareFormat;
use crate::state::{
    QueuedPromptRecord, SESSION_ACTIVE, SESSION_IDLE, SessionRecord, SessionUiRecord, StateStore,
    now_epoch,
};
use crate::tools::ToolContext;
use crate::ui::agents::AgentPane;
use crate::ui::chat::{ChatItem, ChatState, ReplyStats, ToolLogEntry};
use crate::ui::diff::DiffPane;
use crate::ui::math::MathEngine;
use crate::ui::selection::{SelectionSnapshot, TextSelection};
use crate::ui::theme::{Glyphs, SyntaxEngine, Theme};
use crate::ui::util::{TextInput, display_width, popup_rect, slice_chars, truncate_chars};
use crate::ui::worker::{AgentCommand, ModelGroup, UiMessage};
use crate::util::text::one_line;
use anyhow::{Context, Result};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event as CrosstermEvent, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::collections::{HashMap, VecDeque};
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
    Diff,
    Agents,
}

impl Focus {
    fn next(self) -> Self {
        match self {
            Focus::Sessions => Focus::Chat,
            Focus::Chat => Focus::Diff,
            Focus::Diff => Focus::Agents,
            Focus::Agents => Focus::Sessions,
        }
    }

    fn previous(self) -> Self {
        match self {
            Focus::Sessions => Focus::Agents,
            Focus::Chat => Focus::Sessions,
            Focus::Diff => Focus::Chat,
            Focus::Agents => Focus::Diff,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum MainView {
    #[default]
    Chat,
    Diff,
}

/// The two user-facing modes. Plan maps to the plan agent (edit actions are
/// denied except for `.palicode/PLAN.md`); Build maps to the writable build
/// agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiMode {
    Plan,
    #[default]
    Build,
}

impl UiMode {
    fn from_agent(name: &str) -> Self {
        if name.eq_ignore_ascii_case("plan") {
            UiMode::Plan
        } else {
            UiMode::Build
        }
    }

    fn agent_name(self) -> &'static str {
        match self {
            UiMode::Plan => "plan",
            UiMode::Build => "build",
        }
    }

    fn label(self) -> &'static str {
        match self {
            UiMode::Plan => "PLAN",
            UiMode::Build => "BUILD",
        }
    }

    fn describe(self) -> &'static str {
        match self {
            UiMode::Plan => "read-only planning",
            UiMode::Build => "edits enabled",
        }
    }

    fn color(self, theme: &Theme) -> Color {
        match self {
            UiMode::Plan => theme.palette.mode_plan,
            UiMode::Build => theme.palette.mode_build,
        }
    }
}

#[derive(Debug, Clone)]
enum Action {
    PickModel,
    Settings,
    Sessions,
    NewSession,
    Focus(Focus),
    ToolLog,
    ToggleDiffMode,
    ToggleTheme,
    PickTheme,
    Mode(UiMode),
    Agent(String),
    Provider(String),
    CustomCommand(String),
    Skill(String),
    BuiltinCommand {
        name: &'static str,
        description: &'static str,
        takes_args: bool,
    },
    ClearChat,
    Help,
    Quit,
}

impl Action {
    fn label(&self) -> String {
        match self {
            Action::PickModel => "Switch model…".to_string(),
            Action::Settings => "API key: OpenCode…".to_string(),
            Action::Sessions => "Sessions: switch / new / delete…".to_string(),
            Action::NewSession => "New session".to_string(),
            Action::Focus(focus) => match focus {
                Focus::Sessions => "Focus: sessions".to_string(),
                Focus::Chat => "Focus: chat".to_string(),
                Focus::Diff => "Focus: diff".to_string(),
                Focus::Agents => "Focus: agents".to_string(),
            },
            Action::ToolLog => "Open tool log".to_string(),
            Action::ToggleDiffMode => "Diff: toggle unified/split".to_string(),
            Action::ToggleTheme => "Theme: toggle dark/light".to_string(),
            Action::PickTheme => "Theme: choose…".to_string(),
            Action::Mode(mode) => format!("Mode: {}", mode.label()),
            Action::Agent(name) => format!("Agent: {name}"),
            Action::Provider(name) => format!("Switch provider: {name}"),
            Action::CustomCommand(name) => format!("Command: /{name}"),
            Action::Skill(name) => format!("Skill: /{name}"),
            Action::BuiltinCommand { name, .. } => format!("/{name}"),
            Action::ClearChat => "Clear conversation".to_string(),
            Action::Help => "Help".to_string(),
            Action::Quit => "Quit".to_string(),
        }
    }

    fn hint(&self) -> &'static str {
        match self {
            Action::PickModel => "switch provider/model",
            Action::Settings => "save an API key",
            Action::Sessions => "switch, create, or delete sessions",
            Action::NewSession => "start a fresh conversation",
            Action::Focus(Focus::Chat) => "j/k scroll",
            Action::Focus(Focus::Diff) => "a/r hunks",
            Action::Focus(Focus::Agents) => "enter expand",
            Action::Focus(Focus::Sessions) => "enter switch",
            Action::ToolLog => "inspect tool calls",
            Action::ToggleDiffMode => "unified/split",
            Action::ToggleTheme => "dark/light",
            Action::PickTheme => "live theme preview",
            Action::Mode(mode) => mode.describe(),
            Action::Agent(_) => "switch primary agent",
            Action::Provider(_) => "switch provider",
            Action::CustomCommand(_) => "project/user command",
            Action::Skill(_) => "reusable workflow",
            Action::BuiltinCommand { description, .. } => description,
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

struct SettingsState {
    input: TextInput,
    status: Option<(String, Color)>,
}

#[derive(Clone)]
struct SessionMeta {
    id: String,
    title: String,
    turns: usize,
    updated: i64,
    status: String,
}

#[derive(Debug, Clone)]
struct QueuedPrompt {
    text: String,
    queued_at: i64,
}

struct SessionListState {
    selected: usize,
    filter: TextInput,
}

struct RailState {
    tab: RailTab,
}

/// Rail tabs available in the Panes layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RailTab {
    Agents,
    Todos,
    Diff,
    Tools,
}

impl RailTab {
    const ALL: [RailTab; 4] = [
        RailTab::Agents,
        RailTab::Todos,
        RailTab::Diff,
        RailTab::Tools,
    ];

    fn index(self) -> usize {
        match self {
            RailTab::Agents => 0,
            RailTab::Todos => 1,
            RailTab::Diff => 2,
            RailTab::Tools => 3,
        }
    }

    fn from_index(index: usize) -> Self {
        Self::ALL[index % Self::ALL.len()]
    }

    /// Parse the `[tui] rail_tab` config value, defaulting to Agents.
    fn from_config(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "todos" => RailTab::Todos,
            "diff" => RailTab::Diff,
            "tools" => RailTab::Tools,
            _ => RailTab::Agents,
        }
    }

    fn label(self) -> &'static str {
        match self {
            RailTab::Agents => "Agents",
            RailTab::Todos => "Todos",
            RailTab::Diff => "Diff",
            RailTab::Tools => "Tools",
        }
    }

    fn next(self) -> Self {
        Self::from_index(self.index() + 1)
    }

    fn prev(self) -> Self {
        Self::from_index(self.index() + Self::ALL.len() - 1)
    }

    /// Agents and Todos share the stacked inline view; Diff and Tools replace it.
    fn is_stacked(self) -> bool {
        matches!(self, RailTab::Agents | RailTab::Todos)
    }
}

/// Which separator a resize drag is moving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResizeTarget {
    Sidebar,
    Rail,
}

#[derive(Debug, Clone, Copy)]
struct ResizeDrag {
    target: ResizeTarget,
    start_x: u16,
    start_width: u16,
}

#[derive(Clone)]
struct SearchMatch {
    line: usize,
    preview: String,
}

struct SearchState {
    input: TextInput,
    matches: Vec<SearchMatch>,
    selected: usize,
    restore_scroll: u16,
    restore_auto_scroll: bool,
}

struct HistoryState {
    input: TextInput,
    matches: Vec<String>,
    selected: usize,
}

struct ThemePickerState {
    /// `auto` plus every built-in theme name.
    names: Vec<&'static str>,
    selected: usize,
    /// Theme persisted in the config when the picker opened (for the marker).
    current_name: String,
    /// Snapshot restored by Esc.
    original_theme: Box<Theme>,
    original_colorblind: bool,
    /// Previewed colorblind flag; persisted only on Enter.
    colorblind: bool,
}

struct SessionUiState {
    chat: ChatState,
    tools: Vec<ToolLogEntry>,
    diff: DiffPane,
    agents: AgentPane,
    tokens_in: u64,
    tokens_out: u64,
    cache_read: u64,
    cache_write: u64,
    draft: String,
    queue: Vec<QueuedPrompt>,
    stash: VecDeque<String>,
}

impl Default for SessionUiState {
    fn default() -> Self {
        Self {
            chat: ChatState::new(),
            tools: Vec::new(),
            diff: DiffPane::new(),
            agents: AgentPane::new(),
            tokens_in: 0,
            tokens_out: 0,
            cache_read: 0,
            cache_write: 0,
            draft: String::new(),
            queue: Vec::new(),
            stash: VecDeque::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct LayoutAreas {
    sessions: Rect,
    chat: Rect,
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
    Help {
        scroll: u16,
    },
    Palette(PaletteState),
    Models(ModelPicker),
    Theme(ThemePickerState),
    Tools(ToolsOverlay),
    Settings(SettingsState),
    Permissions {
        text: String,
        scroll: u16,
    },
    Mentions(MentionState),
    Commands(CommandState),
    Sessions(SessionListState),
    Rail(RailState),
    PlanReview {
        path: String,
        content: String,
        comments: Vec<String>,
        input: TextInput,
        commenting: bool,
        scroll: u16,
    },
    WorkflowRuns {
        runs: Vec<crate::state::WorkflowRunRecord>,
        selected: usize,
        scroll: u16,
    },
    WorkflowReport {
        title: String,
        report: String,
        scroll: u16,
    },
    Tasks {
        selected: usize,
        scroll: u16,
    },
    Search(SearchState),
    History(HistoryState),
}

#[derive(Debug, Clone)]
enum TaskAction {
    Process(String),
    Workflow(String),
}

#[derive(Debug, Clone)]
struct TaskItem {
    group: &'static str,
    label: String,
    action: Option<TaskAction>,
}

struct Toast {
    text: String,
    color: Color,
    expires: Instant,
}

pub struct App {
    theme: Theme,
    syntax: SyntaxEngine,
    math: MathEngine,
    focus: Focus,
    main_view: MainView,
    session_cursor: usize,
    hovered_session: Option<usize>,
    marquee_tick: usize,
    chat_insert: bool,
    chat: ChatState,
    tools: Vec<ToolLogEntry>,
    diff: DiffPane,
    agents: AgentPane,
    input: TextInput,
    queue: std::collections::VecDeque<QueuedPrompt>,
    stash: VecDeque<String>,
    stash_cursor: Option<usize>,
    last_prompt: Option<String>,
    prompt_history: Vec<String>,
    history_cursor: Option<usize>,
    pending_editor: bool,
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
    active_agent: String,
    ui_mode: UiMode,
    git_branch: Option<String>,
    mode: ApprovalMode,
    effort: Option<String>,
    tokens_in: u64,
    tokens_out: u64,
    cache_read: u64,
    cache_write: u64,
    cost_usd: f64,
    status_line: Option<String>,
    interrupt: std::sync::Arc<std::sync::atomic::AtomicBool>,
    current_session: String,
    session_meta: Vec<SessionMeta>,
    session_states: HashMap<String, SessionUiState>,
    layout: LayoutAreas,
    turn_started: Option<Instant>,
    turn_tools: usize,
    turn_files: usize,
    last_draw: Instant,
    last_input: Instant,
    busy: bool,
    should_quit: bool,
    quit_armed: Option<Instant>,
    keyboard_enhanced: bool,
    dirty: bool,
    spinner: usize,
    status_text: String,
    show_sidebar: bool,
    show_rail: bool,
    pending_hydration: bool,
    connecting: bool,
    cached_groups: Option<Vec<ModelGroup>>,
    todos_cache: Vec<crate::tools::todo::TodoItem>,
    todos_cached: bool,
    hud: bool,
    /// Mouse text selection and the buffer snapshot used to extract it.
    selection: Option<TextSelection>,
    selection_snapshot: Option<SelectionSnapshot>,
    /// Pending click on a tool card: press cell + tool index; resolved on mouse-up.
    pending_tool_click: Option<(u16, u16, usize)>,
    /// Pending click on a turn: press cell + turn head item; resolved on mouse-up.
    pending_turn_click: Option<(u16, u16, usize)>,
    /// Last transcript search query, kept for `n`/`N` after the overlay closes.
    last_search: Option<String>,
    /// Inner transcript rectangle rendered this frame (for tool hit-testing).
    transcript_area: Rect,
    /// Inner text rectangles of the panes rendered this frame.
    text_areas: Vec<Rect>,
    /// Session overrides for Panes geometry (0 = auto from config).
    sidebar_width: u16,
    rail_width: u16,
    /// Active rail tab in the Panes layout.
    rail_tab: RailTab,
    /// Separator column rectangles recorded during the last Panes draw.
    sidebar_separator: Option<Rect>,
    rail_separator: Option<Rect>,
    /// Effective widths of the side panes in the last Panes draw.
    sidebar_width_effective: u16,
    rail_width_effective: u16,
    /// In-progress separator resize, if any.
    resize_drag: Option<ResizeDrag>,
    /// Timestamp/target of the last separator mouse-up, for double-click reset.
    last_separator_up: Option<(Instant, ResizeTarget)>,
    /// Last drawn terminal viewport (used to pick inline vs overlay rails).
    viewport: Rect,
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
        let mut config = config;
        let plain = std::env::var_os("PALICODE_PLAIN").is_some();
        if plain {
            config.tui.motion = crate::config::MotionMode::Off;
            config.tui.spinner = crate::config::SpinnerMode::None;
        }
        let mut theme = Theme::from_name(&config.general.theme);
        if plain
            || config.tui.color == crate::config::ColorMode::Never
            || std::env::var_os("NO_COLOR").is_some()
        {
            theme = Theme::plain();
        }
        theme = theme.with_glyphs(match config.tui.icons {
            crate::config::IconSet::Unicode => crate::ui::theme::Glyphs::unicode(),
            crate::config::IconSet::Ascii => crate::ui::theme::Glyphs::ascii(),
        });
        if config.tui.colorblind_diff {
            theme = theme.with_colorblind_diff();
        }
        let tool_tail_lines = config.tui.tool_tail_lines as usize;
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
                status: session.status.clone(),
            })
            .collect();
        if session_meta.is_empty() {
            session_meta.push(SessionMeta {
                id: bootstrap.session_id.clone(),
                title: "New session".to_string(),
                turns: 0,
                updated: now_epoch(),
                status: SESSION_ACTIVE.to_string(),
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
                status: SESSION_ACTIVE.to_string(),
            });
        }
        let current_session = bootstrap.session_id.clone();
        let git_branch = git_branch(&ctx.cwd);
        let active_agent = store
            .as_ref()
            .and_then(|store| store.session_agent(&current_session).ok().flatten())
            .unwrap_or_else(|| "build".to_string());
        let ui_mode = UiMode::from_agent(&active_agent);
        let custom_commands =
            crate::commands::CommandRegistry::load(&ctx.cwd, config.project_trusted);
        let skills = crate::skills::SkillRegistry::load(&ctx.cwd, config.project_trusted);
        let mention_files = crate::context::mention::load_cached(&ctx.cwd).unwrap_or_default();
        let sidebar_width = config.tui.sidebar_width;
        let rail_width = config.tui.rail_width;
        let rail_tab = RailTab::from_config(&config.tui.rail_tab);
        let mut app = Self {
            theme,
            syntax: SyntaxEngine::new(),
            math: MathEngine::new(config.tui.math),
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
            diff: DiffPane::new(),
            agents: AgentPane::new(),
            input: TextInput::new(),
            queue: std::collections::VecDeque::new(),
            stash: VecDeque::new(),
            stash_cursor: None,
            last_prompt: None,
            prompt_history: Vec::new(),
            history_cursor: None,
            pending_editor: false,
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
            active_agent,
            ui_mode,
            git_branch,
            mode,
            effort,
            tokens_in: 0,
            tokens_out: 0,
            cache_read: 0,
            cache_write: 0,
            cost_usd: 0.0,
            status_line: None,
            interrupt: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            current_session,
            session_meta,
            session_states: HashMap::new(),
            layout: LayoutAreas::default(),
            turn_started: None,
            turn_tools: 0,
            turn_files: 0,
            last_draw: Instant::now(),
            last_input: Instant::now(),
            busy: false,
            should_quit: false,
            quit_armed: None,
            keyboard_enhanced: false,
            dirty: true,
            spinner: 0,
            status_text: "ready".to_string(),
            show_sidebar: true,
            show_rail: true,
            pending_hydration: false,
            connecting: false,
            cached_groups: None,
            todos_cache: Vec::new(),
            todos_cached: false,
            hud: false,
            selection: None,
            selection_snapshot: None,
            pending_tool_click: None,
            pending_turn_click: None,
            last_search: None,
            transcript_area: Rect::default(),
            text_areas: Vec::new(),
            sidebar_width,
            rail_width,
            rail_tab,
            sidebar_separator: None,
            rail_separator: None,
            sidebar_width_effective: 0,
            rail_width_effective: 0,
            resize_drag: None,
            last_separator_up: None,
            viewport: Rect::default(),
        };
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
        if app.ui_mode == UiMode::Plan {
            app.chat.push_info(
                "Recovered in PLAN mode (read-only). Shift+Tab or Ctrl+P switches to BUILD.",
            );
            app.status_text = "plan mode".to_string();
        }
        app.chat.tail_lines = tool_tail_lines;
        app.chat.tool_density = app.config.tui.tool_density;
        app.chat.code_wrap = app.config.tui.code_wrap;
        app
    }

    pub async fn run(&mut self, terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
        self.send(AgentCommand::RefreshStatusLine);
        let mut events = EventStream::new();
        let mut ticker = tokio::time::interval(Duration::from_millis(33));
        let mut painted = false;
        loop {
            // Hand off to $VISUAL/$EDITOR before the next frame: the key handler
            // has no terminal handle, so it only raises this flag.
            if self.pending_editor {
                self.pending_editor = false;
                self.run_pending_editor(terminal);
            }
            // Streaming tokens redraw at 30 fps; input echo and terminal
            // resizes still get 60 fps so typing never feels laggy.
            let settling = self.last_input.elapsed() > Duration::from_millis(150);
            let budget = if self.busy && settling { 33 } else { 16 };
            if self.dirty && self.last_draw.elapsed() >= Duration::from_millis(budget) {
                let _timing = crate::trace::frame();
                terminal.draw(|frame| self.draw(frame))?;
                if !painted {
                    painted = true;
                    crate::trace::mark("startup:first_paint");
                }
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
        if self.spinner.is_multiple_of(3) {
            self.marquee_tick = self.marquee_tick.wrapping_add(1);
        }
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
        let animating_sessions = self.config.tui.motion_enabled()
            && (self.hovered_session.is_some() || self.focus == Focus::Sessions);
        if self.busy || agents_running || self.toast.is_some() || animating_sessions {
            self.dirty = true;
        }
    }

    fn on_terminal_event(&mut self, event: CrosstermEvent) {
        match event {
            CrosstermEvent::Key(key) if key.kind != KeyEventKind::Release => {
                self.handle_key(key);
            }
            CrosstermEvent::Paste(text) => {
                self.clear_selection();
                self.handle_paste(&text);
                self.dirty = true;
            }
            CrosstermEvent::Mouse(mouse) => {
                self.handle_mouse(mouse);
                self.dirty = true;
            }
            CrosstermEvent::Resize(_, _) => {
                self.clear_selection();
                self.dirty = true;
            }
            _ => {}
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        let scroll = match mouse.kind {
            MouseEventKind::ScrollUp => Some(true),
            MouseEventKind::ScrollDown => Some(false),
            _ => None,
        };
        if let Some(up) = scroll {
            self.clear_selection();
            if let Some(approval) = &mut self.approval {
                approval.scroll = if up {
                    approval.scroll.saturating_sub(2)
                } else {
                    approval.scroll.saturating_add(2)
                };
                self.dirty = true;
                return;
            }
            if let Some(question) = &mut self.question {
                if !question.request.choices.is_empty() {
                    question.selected = if up {
                        question.selected.saturating_sub(1)
                    } else {
                        (question.selected + 1).min(question.request.choices.len() - 1)
                    };
                    self.dirty = true;
                }
                return;
            }
            if self.overlay.is_some() {
                self.handle_overlay_scroll(if up { -1 } else { 1 });
                self.dirty = true;
                return;
            }
        }
        if self.approval.is_some() || self.overlay.is_some() || self.question.is_some() {
            self.clear_selection();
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
                if let Some(target) = self.separator_at(mouse.column, mouse.row) {
                    self.begin_resize(target, mouse.column);
                    return;
                }
                self.pending_tool_click = self.tool_click_at(mouse.column, mouse.row);
                self.pending_turn_click = self.turn_click_at(mouse.column, mouse.row);
                self.handle_mouse_click(mouse.column, mouse.row);
                self.begin_selection(mouse.column, mouse.row);
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.resize_drag.is_some() {
                    self.update_resize(mouse.column);
                    return;
                }
                self.extend_selection(mouse.column, mouse.row)
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(drag) = self.resize_drag.take() {
                    self.last_separator_up = Some((Instant::now(), drag.target));
                    self.dirty = true;
                    return;
                }
                let pending_tool = self.pending_tool_click.take();
                let pending_turn = self.pending_turn_click.take();
                let dragged = self
                    .selection
                    .as_ref()
                    .is_some_and(|selection| selection.dragged);
                self.finish_selection();
                if let Some(turn) =
                    resolve_turn_click(pending_turn, mouse.column, mouse.row, dragged)
                {
                    self.chat.focus = Some(turn);
                    self.dirty = true;
                }
                if let Some(tool_index) =
                    resolve_tool_click(pending_tool, mouse.column, mouse.row, dragged)
                {
                    self.toggle_tool_card(tool_index);
                }
            }
            _ => {}
        }
    }

    /// Which separator (if any) sits under a screen cell.
    fn separator_at(&self, x: u16, y: u16) -> Option<ResizeTarget> {
        if self
            .sidebar_separator
            .is_some_and(|rect| rect_contains(rect, x, y))
        {
            return Some(ResizeTarget::Sidebar);
        }
        if self
            .rail_separator
            .is_some_and(|rect| rect_contains(rect, x, y))
        {
            return Some(ResizeTarget::Rail);
        }
        None
    }

    /// Begin a resize drag, or reset the pane on a quick double-click.
    fn begin_resize(&mut self, target: ResizeTarget, x: u16) {
        let now = Instant::now();
        if let Some((at, last)) = self.last_separator_up
            && last == target
            && now.duration_since(at) <= Duration::from_millis(400)
        {
            self.last_separator_up = None;
            self.reset_pane_width(target);
            return;
        }
        let start_width = match target {
            ResizeTarget::Sidebar => self.sidebar_width_effective,
            ResizeTarget::Rail => self.rail_width_effective,
        };
        self.resize_drag = Some(ResizeDrag {
            target,
            start_x: x,
            start_width,
        });
        self.dirty = true;
    }

    fn update_resize(&mut self, x: u16) {
        let Some(drag) = self.resize_drag else {
            return;
        };
        let dx = x as i32 - drag.start_x as i32;
        let (min, max) = width_bounds(drag.target);
        let width = resize_width(drag.start_width, drag.target, dx, min, max);
        match drag.target {
            ResizeTarget::Sidebar => self.sidebar_width = width,
            ResizeTarget::Rail => self.rail_width = width,
        }
        self.dirty = true;
    }

    /// Double-click reset: drop the session override and return to auto width.
    fn reset_pane_width(&mut self, target: ResizeTarget) {
        match target {
            ResizeTarget::Sidebar => self.sidebar_width = 0,
            ResizeTarget::Rail => self.rail_width = 0,
        }
        self.dirty = true;
        self.notify(
            match target {
                ResizeTarget::Sidebar => "Sidebar width reset",
                ResizeTarget::Rail => "Rail width reset",
            },
            self.theme.palette.accent,
        );
    }

    /// Tool card under a screen cell, if the cell is inside the transcript.
    fn tool_click_at(&self, x: u16, y: u16) -> Option<(u16, u16, usize)> {
        let area = self.transcript_area;
        if !rect_contains(area, x, y) {
            return None;
        }
        let line = self.chat.scroll as usize + (y - area.y) as usize;
        self.chat.tool_at_line(line).map(|index| (x, y, index))
    }

    /// Turn under a screen cell, if the cell is inside the transcript.
    fn turn_click_at(&self, x: u16, y: u16) -> Option<(u16, u16, usize)> {
        let area = self.transcript_area;
        if !rect_contains(area, x, y) {
            return None;
        }
        let line = self.chat.scroll as usize + (y - area.y) as usize;
        self.chat.turn_at_line(line).map(|index| (x, y, index))
    }

    fn toggle_tool_card(&mut self, index: usize) {
        if let Some(tool) = self.tools.get_mut(index) {
            tool.expanded = !tool.expanded;
            self.chat.invalidate_transcript();
            self.dirty = true;
        }
    }

    fn begin_selection(&mut self, x: u16, y: u16) {
        let Some(area) = self
            .text_areas
            .iter()
            .copied()
            .find(|area| rect_contains(*area, x, y))
        else {
            self.clear_selection();
            return;
        };
        self.selection = Some(TextSelection::new(area, x, y));
        self.selection_snapshot = None;
        self.dirty = true;
    }

    fn extend_selection(&mut self, x: u16, y: u16) {
        if let Some(selection) = &mut self.selection {
            let area = selection.area;
            if area.width == 0 || area.height == 0 {
                return;
            }
            let x = x.clamp(area.left(), area.right().saturating_sub(1));
            let y = y.clamp(area.top(), area.bottom().saturating_sub(1));
            selection.extend(x, y);
            self.dirty = true;
        }
    }

    /// Mouse-up: copy a completed drag, then drop the highlight.
    fn finish_selection(&mut self) {
        let Some(selection) = self.selection.take() else {
            return;
        };
        let snapshot = self.selection_snapshot.take();
        if !selection.dragged {
            self.dirty = true;
            return;
        }
        let text = snapshot
            .as_ref()
            .map(|snapshot| selection.text(snapshot))
            .unwrap_or_default();
        if text.trim().is_empty() {
            self.notify("Nothing to copy", self.theme.palette.warning);
        } else {
            self.copy_text(&text);
        }
        self.dirty = true;
    }

    fn clear_selection(&mut self) {
        if self.selection.take().is_some() || self.selection_snapshot.take().is_some() {
            self.dirty = true;
        }
    }

    /// Paint the drag highlight into the frame, then capture its cells for the
    /// mouse-up copy. Runs after every widget so overlays are included exactly
    /// as the user sees them.
    fn render_selection(&mut self, buffer: &mut Buffer) {
        let Some(selection) = self.selection else {
            self.selection_snapshot = None;
            return;
        };
        crate::ui::selection::highlight(&selection, buffer, self.theme.palette.selection_bg);
        self.selection_snapshot = Some(crate::ui::selection::snapshot(buffer, selection.area));
    }

    /// Move the selection in whichever list overlay is open. Wheel events route
    /// here before the overlay early-return in `handle_mouse`.
    fn handle_overlay_scroll(&mut self, delta: isize) {
        let tools_len = self.tools.len();
        let models_len = match &self.overlay {
            Some(Overlay::Models(picker)) => filtered_models(picker).len(),
            _ => 0,
        };
        let sessions_len = match &self.overlay {
            Some(Overlay::Sessions(state)) => self.filtered_sessions(&state.filter.value()).len(),
            _ => 0,
        };
        let palette_len = match &self.overlay {
            Some(Overlay::Palette(state)) => self.filtered_actions(&state.input.value()).len(),
            _ => 0,
        };
        let commands_len = match &self.overlay {
            Some(Overlay::Commands(state)) => state.entries.len(),
            _ => 0,
        };
        let mentions_len = match &self.overlay {
            Some(Overlay::Mentions(state)) => state.matches.len(),
            _ => 0,
        };
        let workflow_len = match &self.overlay {
            Some(Overlay::WorkflowRuns { runs, .. }) => runs.len(),
            _ => 0,
        };
        let tasks_len = match &self.overlay {
            Some(Overlay::Tasks { .. }) => self.task_items().len(),
            _ => 0,
        };
        let search_len = match &self.overlay {
            Some(Overlay::Search(state)) => state.matches.len(),
            _ => 0,
        };
        let history_len = match &self.overlay {
            Some(Overlay::History(state)) => state.matches.len(),
            _ => 0,
        };
        let glyphs = self.theme.glyphs;
        let plain = self.plain_active();
        let Some(overlay) = &mut self.overlay else {
            return;
        };
        match overlay {
            Overlay::Search(state) => {
                step(&mut state.selected, search_len, delta);
                let line = state.matches.get(state.selected).map(|entry| entry.line);
                if let Some(line) = line {
                    self.chat.set_search_active(state.selected);
                    self.chat.scroll_to_line(line);
                }
            }
            Overlay::History(state) => step(&mut state.selected, history_len, delta),
            Overlay::Tasks { selected, .. } => step(selected, tasks_len, delta),
            Overlay::WorkflowRuns { selected, .. } => step(selected, workflow_len, delta),
            Overlay::Tools(state) => step(&mut state.selected, tools_len, delta),
            Overlay::Theme(state) => {
                step(&mut state.selected, state.names.len(), delta);
                if let Some(name) = state.names.get(state.selected) {
                    self.theme = resolve_theme(name, glyphs, plain, state.colorblind);
                }
            }
            Overlay::Models(picker) => step(&mut picker.selected, models_len, delta),
            Overlay::Sessions(state) => step(&mut state.selected, sessions_len, delta),
            Overlay::Palette(state) => step(&mut state.selected, palette_len, delta),
            Overlay::Commands(state) => step(&mut state.selected, commands_len, delta),
            Overlay::Mentions(state) => step(&mut state.selected, mentions_len, delta),
            Overlay::Permissions { scroll, .. } => {
                *scroll = if delta < 0 {
                    scroll.saturating_sub(1)
                } else {
                    scroll.saturating_add(1)
                };
            }
            Overlay::Help { scroll }
            | Overlay::PlanReview { scroll, .. }
            | Overlay::WorkflowReport { scroll, .. } => {
                *scroll = if delta < 0 {
                    scroll.saturating_sub(1)
                } else {
                    scroll.saturating_add(1)
                };
            }
            Overlay::Settings(_) | Overlay::Rail(_) => {}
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
            self.handle_overlay_scroll(delta);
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
        } else if rect_contains(self.layout.agents, x, y) {
            self.focus_pane(Focus::Agents, false);
        }
    }

    fn handle_paste(&mut self, text: &str) {
        self.last_input = Instant::now();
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
            Some(Overlay::Sessions(state)) => {
                for ch in chat_paste.chars() {
                    state.filter.insert(ch);
                }
                state.selected = 0;
            }
            Some(Overlay::Help { .. })
            | Some(Overlay::Theme(_))
            | Some(Overlay::Tools(_))
            | Some(Overlay::Permissions { .. })
            | Some(Overlay::Mentions(_))
            | Some(Overlay::Commands(_))
            | Some(Overlay::Rail(_))
            | Some(Overlay::PlanReview { .. })
            | Some(Overlay::WorkflowRuns { .. })
            | Some(Overlay::WorkflowReport { .. })
            | Some(Overlay::Tasks { .. })
            | Some(Overlay::Search(_))
            | Some(Overlay::History(_)) => {}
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
        self.last_input = Instant::now();
        self.clear_selection();
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.handle_ctrl_c();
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

        // Ctrl+F is a global transcript search; it may replace any picker.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('f') {
            if matches!(self.overlay, Some(Overlay::Search(_))) {
                self.close_search(false);
            } else {
                self.close_overlay();
                self.open_search("");
            }
            return;
        }

        // In chat normal mode Esc clears turn focus before returning to insert.
        if key.code == KeyCode::Esc
            && self.overlay.is_none()
            && self.focus == Focus::Chat
            && !self.chat_insert
            && self.chat.focus.is_some()
        {
            self.chat.focus = None;
            self.dirty = true;
            return;
        }

        if key.code == KeyCode::F(1) {
            self.close_overlay();
            self.overlay = Some(Overlay::Help { scroll: 0 });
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

        if key.code == KeyCode::F(12) {
            self.hud = !self.hud;
            self.dirty = true;
            return;
        }

        // Ctrl+K is the one global chord that may replace an open overlay: the
        // palette is the escape hatch from any picker (README: "from
        // anywhere"). It still toggles itself closed when already open.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('k') {
            if matches!(self.overlay, Some(Overlay::Palette(_))) {
                self.close_overlay();
            } else {
                self.close_overlay();
                self.open_palette();
            }
            return;
        }

        // Panes rail tabs: Alt+1..4 selects a tab when the rail is inline or
        // when the Ctrl+E rail overlay is open. Other overlays keep their keys.
        if self.config.tui.layout == crate::config::LayoutMode::Panes
            && key.modifiers.contains(KeyModifiers::ALT)
            && let Some(tab) = alt_rail_tab(key.code)
            && (self.overlay.is_none() || matches!(self.overlay, Some(Overlay::Rail(_))))
        {
            if let Some(Overlay::Rail(state)) = &mut self.overlay {
                state.tab = tab;
            }
            self.rail_tab = tab;
            self.dirty = true;
            self.notify(format!("Rail: {}", tab.label()), self.theme.palette.accent);
            return;
        }

        // Other global chords must not mutate state underneath an overlay.
        // Esc (and the overlay's own close keys) still work.
        if self.overlay.is_some() {
            self.handle_overlay_key(key);
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL)
            && key.code == KeyCode::Char('o')
            && self.overlay.is_none()
            && self.approval.is_none()
            && self.question.is_none()
        {
            let expand = !self.tools.iter().all(|tool| tool.expanded);
            for tool in &mut self.tools {
                tool.expanded = expand;
            }
            self.chat.invalidate_transcript();
            self.notify(
                if expand {
                    "Tool cards expanded"
                } else {
                    "Tool cards collapsed"
                },
                self.theme.palette.dim,
            );
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('x') {
            if let Some(queued) = self.queue.pop_back() {
                self.notify(
                    format!(
                        "Removed queued prompt: {}",
                        truncate_chars(&queued.text, 40)
                    ),
                    self.theme.palette.warning,
                );
            }
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('b') {
            if self.config.tui.layout == crate::config::LayoutMode::Focus {
                self.open_session_list();
                return;
            }
            // Without room for an inline sidebar, Ctrl+B opens the session list
            // overlay instead of toggling an invisible pane.
            if self.viewport.width < PANES_SIDEBAR_BREAKPOINT {
                self.open_session_list();
                return;
            }
            self.show_sidebar = !self.show_sidebar;
            self.notify(
                if self.show_sidebar {
                    "Sidebar shown"
                } else {
                    "Sidebar hidden (Ctrl+B overlay)"
                },
                self.theme.palette.accent,
            );
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('e') {
            if self.config.tui.layout == crate::config::LayoutMode::Focus {
                self.open_rail(self.rail_tab);
                return;
            }
            // Below the three-column breakpoint the rail lives in the Ctrl+E
            // overlay instead of taking width from the transcript.
            if self.viewport.width < PANES_RAIL_BREAKPOINT {
                if matches!(self.overlay, Some(Overlay::Rail(_))) {
                    self.close_overlay();
                } else {
                    self.open_rail(self.rail_tab);
                }
                return;
            }
            self.show_rail = !self.show_rail;
            self.notify(
                if self.show_rail {
                    "Rail shown"
                } else {
                    "Rail hidden (Ctrl+E overlay)"
                },
                self.theme.palette.accent,
            );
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

        if key.code == KeyCode::Esc && self.busy {
            self.interrupt
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.status_text = "interrupting".to_string();
            self.notify("Interrupting…", self.theme.palette.warning);
            return;
        }

        if self.config.tui.layout == crate::config::LayoutMode::Focus
            && self.main_view == MainView::Diff
        {
            // Plan/Build stays reachable from the diff view, matching the
            // "from anywhere" promise in the README.
            let control = key.modifiers.contains(KeyModifiers::CONTROL);
            if (matches!(key.code, KeyCode::Tab | KeyCode::BackTab) && !control)
                || (control && key.code == KeyCode::Char('p'))
            {
                self.toggle_ui_mode();
                return;
            }
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('c')) {
                // Leave the diff *and* restore chat focus so typing works.
                self.focus_pane(Focus::Chat, false);
                self.dirty = true;
                return;
            }
            if key.code == KeyCode::Char('?') {
                self.overlay = Some(Overlay::Help { scroll: 0 });
                self.dirty = true;
                return;
            }
            if key.code == KeyCode::Char('q') {
                self.request_quit();
                return;
            }
            self.handle_diff_key(key);
            return;
        }

        // Ctrl+Tab moves panes/views; plain Tab toggles Plan/Build.
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Tab | KeyCode::BackTab)
        {
            let forward = key.code == KeyCode::Tab;
            if self.config.tui.layout == crate::config::LayoutMode::Focus {
                self.main_view = match self.main_view {
                    MainView::Chat => MainView::Diff,
                    MainView::Diff => MainView::Chat,
                };
            } else {
                let next = if forward {
                    self.focus.next()
                } else {
                    self.focus.previous()
                };
                self.focus_pane(next, false);
            }
            self.dirty = true;
            return;
        }

        if key.code == KeyCode::BackTab {
            self.toggle_ui_mode();
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('p') {
            self.toggle_ui_mode();
            return;
        }
        if self.focus == Focus::Chat && self.chat_insert {
            self.handle_chat_insert(key);
            return;
        }

        if key.code == KeyCode::Tab {
            self.toggle_ui_mode();
            return;
        }

        self.handle_normal_key(key);
    }

    /// Ctrl+C interrupts first and quits on a second press within 1.5s.
    fn handle_ctrl_c(&mut self) {
        let now = Instant::now();
        if self
            .quit_armed
            .is_some_and(|at| now.duration_since(at) < Duration::from_millis(1500))
        {
            self.should_quit = true;
            return;
        }
        self.quit_armed = Some(now);
        if self.approval.is_some() || self.question.is_some() || self.overlay.is_some() {
            self.notify("Ctrl+C again to quit", self.theme.palette.warning);
            return;
        }
        if self.busy {
            self.interrupt
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.status_text = "interrupting".to_string();
            self.notify(
                "Interrupting — Ctrl+C again to quit",
                self.theme.palette.warning,
            );
        } else {
            self.notify("Press Ctrl+C again to quit", self.theme.palette.warning);
        }
    }

    /// Quit from normal mode. A running turn requires a second press so a
    /// stray `q` never throws away in-flight work.
    fn request_quit(&mut self) {
        if !self.busy {
            self.should_quit = true;
            return;
        }
        let now = Instant::now();
        if self
            .quit_armed
            .is_some_and(|at| now.duration_since(at) < Duration::from_millis(1500))
        {
            self.should_quit = true;
        } else {
            self.quit_armed = Some(now);
            self.notify(
                "Turn running — press q again to quit",
                self.theme.palette.warning,
            );
        }
    }

    fn handle_chat_insert(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('r') {
            self.open_history();
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('s') {
            self.stash_or_cycle();
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Enter {
            if !self.steer() {
                self.input.insert_newline();
            }
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('j') {
            self.input.insert_newline();
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('v') {
            self.paste_image();
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('a') => {
                    self.input.home();
                    return;
                }
                KeyCode::Char('u') => {
                    self.input.delete_to_start();
                    return;
                }
                KeyCode::Char('w') => {
                    self.input.delete_word_back();
                    return;
                }
                _ => {}
            }
        }
        if key.modifiers.contains(KeyModifiers::ALT) {
            match key.code {
                KeyCode::Left => {
                    self.input.move_word_left();
                    return;
                }
                KeyCode::Right => {
                    self.input.move_word_right();
                    return;
                }
                KeyCode::Enter => {
                    self.input.insert_newline();
                    return;
                }
                KeyCode::Char('g') => {
                    self.request_editor();
                    return;
                }
                _ => {}
            }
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
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.input.insert_newline()
            }
            KeyCode::Enter => self.submit_input(),
            KeyCode::Tab => {
                self.input.insert(' ');
                self.input.insert(' ');
            }
            KeyCode::Backspace => self.input.backspace(),
            KeyCode::Delete => self.input.delete(),
            KeyCode::Left => self.input.left(),
            KeyCode::Right => self.input.right(),
            KeyCode::Home => self.input.home(),
            KeyCode::End => self.input.end(),
            KeyCode::Up => {
                if self.input.value().contains('\n') {
                    self.input.move_up();
                } else {
                    self.chat.scroll_by(-3);
                }
            }
            KeyCode::Down => {
                if self.input.value().contains('\n') {
                    self.input.move_down();
                } else {
                    self.chat.scroll_by(3);
                }
            }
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
                self.request_quit();
            } else {
                self.focus_pane(Focus::Chat, false);
            }
            return;
        }
        if crate::config::KeybindingsConfig::matches(&bindings.help, key.code, control) {
            self.overlay = Some(Overlay::Help { scroll: 0 });
            return;
        }
        // `n`/`N` navigate search matches while a query is active; otherwise
        // they keep their existing new-session behaviour.
        if self.focus == Focus::Chat
            && !self.chat_insert
            && !self.chat.search_highlight().is_empty()
            && matches!(key.code, KeyCode::Char('n') | KeyCode::Char('N'))
            && !control
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            self.jump_search_match(key.code == KeyCode::Char('n'));
            return;
        }
        if crate::config::KeybindingsConfig::matches(&bindings.new_session, key.code, control)
            && self.focus != Focus::Diff
        {
            // The diff view owns n/N for pending-hunk navigation.
            self.new_session();
            return;
        }
        if crate::config::KeybindingsConfig::matches(&bindings.toggle_diff, key.code, control)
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
        if crate::config::KeybindingsConfig::matches(&bindings.focus_agents, key.code, control)
            && self.focus == Focus::Chat
        {
            self.focus_pane(Focus::Agents, false);
            return;
        }
        if crate::config::KeybindingsConfig::matches(&bindings.cycle_agent, key.code, control)
            && !self.busy
        {
            self.cycle_agent(true);
            return;
        }
        if control {
            return;
        }
        match key.code {
            // These two have no `[keybindings]` field, so they cannot be
            // config-driven; everything else above is.
            KeyCode::Char('m') => {
                self.open_models();
                return;
            }
            KeyCode::Char('t') => {
                self.open_tools();
                return;
            }
            KeyCode::Esc => {
                if self.focus == Focus::Chat {
                    if self.chat.focus.take().is_some() {
                        self.dirty = true;
                        return;
                    }
                    // Back out to insert without discarding the draft.
                    self.main_view = MainView::Chat;
                    self.chat_insert = true;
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
            KeyCode::Char('[') => {
                if let Some(index) = self.chat.prev_turn() {
                    self.chat.scroll_turn_into_view(index);
                    self.dirty = true;
                }
            }
            KeyCode::Char(']') => {
                if let Some(index) = self.chat.next_turn() {
                    self.chat.scroll_turn_into_view(index);
                    self.dirty = true;
                }
            }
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
            KeyCode::Char('o') => self.toggle_turn_tools(),
            KeyCode::Char('r') => {
                if let Some(prompt) = self.last_prompt.clone() {
                    self.input.set(prompt);
                    self.submit_input();
                }
            }
            KeyCode::Char('y') => {
                if let Some(text) = self.focused_turn_text() {
                    self.copy_text(&text);
                } else if let Some(text) = self.chat.last_error().map(str::to_string) {
                    self.copy_text(&text);
                } else {
                    self.notify("Nothing to copy", self.theme.palette.warning);
                }
            }
            KeyCode::Char('Y') => {
                let code = self
                    .chat
                    .focus
                    .and_then(|index| self.chat.turn_code_block(index));
                match code {
                    Some(code) => self.copy_text(&code),
                    None => self.notify(
                        "No code block in the focused turn",
                        self.theme.palette.warning,
                    ),
                }
            }
            KeyCode::Char('Q') => self.quote_focused_turn(),
            _ => {}
        }
    }

    fn focused_turn_text(&self) -> Option<String> {
        self.chat
            .focus
            .and_then(|index| self.chat.turn_text(index, &self.tools))
    }

    fn toggle_turn_tools(&mut self) {
        let Some((start, end)) = self.chat.focused_turn_range() else {
            if let Some(tool) = self.tools.last_mut() {
                tool.expanded = !tool.expanded;
                self.chat.invalidate_transcript();
            }
            return;
        };
        let indices: Vec<usize> = self.chat.items[start..end]
            .iter()
            .filter_map(|item| match item {
                ChatItem::Tool(index) => Some(*index),
                _ => None,
            })
            .collect();
        if indices.is_empty() {
            self.notify("No tool cards in this turn", self.theme.palette.dim);
            return;
        }
        let expand = indices
            .iter()
            .any(|index| self.tools.get(*index).is_some_and(|tool| !tool.expanded));
        for index in indices {
            if let Some(tool) = self.tools.get_mut(index) {
                tool.expanded = expand;
            }
        }
        self.chat.invalidate_transcript();
        self.notify(
            if expand {
                "Turn tools expanded"
            } else {
                "Turn tools collapsed"
            },
            self.theme.palette.dim,
        );
    }

    fn quote_focused_turn(&mut self) {
        let Some(text) = self.focused_turn_text() else {
            self.notify("Focus a turn with [ or ] first", self.theme.palette.warning);
            return;
        };
        let quoted: Vec<String> = text
            .lines()
            .map(|line| {
                if line.is_empty() {
                    ">".to_string()
                } else {
                    format!("> {line}")
                }
            })
            .collect();
        let block = format!("{}\n\n", quoted.join("\n"));
        let existing = self.input.value();
        self.input.set(if existing.is_empty() {
            block
        } else {
            format!("{existing}\n{block}")
        });
        self.main_view = MainView::Chat;
        self.chat_insert = true;
        self.dirty = true;
    }

    fn jump_search_match(&mut self, forward: bool) {
        let Some(query) = self.last_search.clone() else {
            self.notify("No search query", self.theme.palette.warning);
            return;
        };
        let active_line = self.chat.search_active_line();
        let matches = self.chat.run_search(&query);
        if matches.is_empty() {
            self.notify("No transcript matches", self.theme.palette.warning);
            return;
        }
        if let Some(line) = active_line
            && let Some(position) = matches
                .iter()
                .position(|(match_line, _)| *match_line == line)
        {
            self.chat.set_search_active(position);
        }
        if let Some(line) = self.chat.search_step(forward) {
            self.chat.scroll_to_line(line);
            self.dirty = true;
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
            KeyCode::Char('n') => {
                if !self.diff.next_pending(true) {
                    self.notify("No pending hunks", self.theme.palette.success);
                }
            }
            KeyCode::Char('N') => {
                if !self.diff.next_pending(false) {
                    self.notify("No pending hunks", self.theme.palette.success);
                }
            }
            KeyCode::Char('C') => {
                if self.diff.files.is_empty() {
                    self.notify("No diffs to commit", self.theme.palette.warning);
                } else if self.diff.pending_hunks() > 0 {
                    self.notify(
                        format!("{} hunk(s) still need review", self.diff.pending_hunks()),
                        self.theme.palette.warning,
                    );
                } else {
                    self.main_view = MainView::Chat;
                    self.chat_insert = true;
                    self.input
                        .set("Commit the reviewed changes with a concise message.");
                    self.notify("Ready to commit — press Enter", self.theme.palette.success);
                }
            }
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
            KeyCode::Char('g') | KeyCode::Char('G') => Some(ApprovalResponse::AllowSaved),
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
                ApprovalResponse::AllowSaved => format!("Saved a grant for {tool}"),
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

    /// True when this key should move a list selection (or scroll) in vim
    /// style. Modified chords such as Ctrl+K stay reserved for globals.
    fn vim_nav_motion(&self, key: KeyEvent) -> bool {
        self.config.tui.vim_nav
            && !key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
    }

    fn handle_overlay_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            if matches!(self.overlay, Some(Overlay::Search(_))) {
                self.close_search(false);
            } else {
                self.close_overlay();
            }
            return;
        }
        // Settings toggles close their own overlay when it is already open
        // (the open path lives in handle_key).
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && key.code == KeyCode::Char(',')
            && matches!(self.overlay, Some(Overlay::Settings(_)))
        {
            self.close_overlay();
            return;
        }
        // These global chords must not reach overlay inputs either: no typing
        // a stray letter into a filter while the user meant a command.
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('o' | 'x' | 'b' | 'e' | 'k'))
        {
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
        let mut switch_to: Option<String> = None;
        let mut delete_target: Option<String> = None;
        let mut approve_plan = false;
        let mut request_plan_changes = false;
        let mut plan_comments = String::new();
        let mut workflow_report: Option<(String, String)> = None;
        let mut task_pause: Option<TaskAction> = None;
        let mut task_stop: Option<TaskAction> = None;
        let mut theme_apply: Option<(String, bool)> = None;
        let task_len = self.task_items().len();

        match &mut overlay {
            Overlay::Help { scroll } => match key.code {
                KeyCode::Char('?') | KeyCode::Char('q') => close = true,
                KeyCode::Up => *scroll = scroll.saturating_sub(1),
                KeyCode::Down => *scroll = scroll.saturating_add(1),
                KeyCode::Char('k') if self.vim_nav_motion(key) => {
                    *scroll = scroll.saturating_sub(1);
                }
                KeyCode::Char('j') if self.vim_nav_motion(key) => {
                    *scroll = scroll.saturating_add(1);
                }
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::PageDown => *scroll = scroll.saturating_add(10),
                _ => {}
            },
            Overlay::Mentions(state) => match key.code {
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
            Overlay::Search(state) => match key.code {
                KeyCode::Enter => {
                    if let Some(entry) = state.matches.get(state.selected) {
                        self.chat.set_search_active(state.selected);
                        self.chat.scroll_to_line(entry.line);
                    }
                    self.last_search = Some(state.input.value());
                    close = true;
                }
                KeyCode::Up => {
                    state.selected = state.selected.saturating_sub(1);
                    self.commit_search_selection(state);
                }
                KeyCode::Down => {
                    if !state.matches.is_empty() {
                        state.selected = (state.selected + 1).min(state.matches.len() - 1);
                    }
                    self.commit_search_selection(state);
                }
                KeyCode::Char('k') if self.vim_nav_motion(key) => {
                    state.selected = state.selected.saturating_sub(1);
                    self.commit_search_selection(state);
                }
                KeyCode::Char('j') if self.vim_nav_motion(key) => {
                    if !state.matches.is_empty() {
                        state.selected = (state.selected + 1).min(state.matches.len() - 1);
                    }
                    self.commit_search_selection(state);
                }
                KeyCode::Backspace => {
                    state.input.backspace();
                    self.refresh_search_overlay(state);
                }
                KeyCode::Delete => {
                    state.input.delete();
                    self.refresh_search_overlay(state);
                }
                KeyCode::Left => state.input.left(),
                KeyCode::Right => state.input.right(),
                KeyCode::Home => state.input.home(),
                KeyCode::End => state.input.end(),
                KeyCode::Char(ch)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    state.input.insert(ch);
                    self.refresh_search_overlay(state);
                }
                _ => {}
            },
            Overlay::History(state) => match key.code {
                KeyCode::Enter => {
                    self.insert_history(state);
                    close = true;
                }
                KeyCode::Up => state.selected = state.selected.saturating_sub(1),
                KeyCode::Down => {
                    if !state.matches.is_empty() {
                        state.selected = (state.selected + 1).min(state.matches.len() - 1);
                    }
                }
                KeyCode::Char('k') if self.vim_nav_motion(key) => {
                    state.selected = state.selected.saturating_sub(1);
                }
                KeyCode::Char('j') if self.vim_nav_motion(key) => {
                    if !state.matches.is_empty() {
                        state.selected = (state.selected + 1).min(state.matches.len() - 1);
                    }
                }
                KeyCode::Backspace => {
                    state.input.backspace();
                    self.refresh_history(state);
                }
                KeyCode::Delete => {
                    state.input.delete();
                    self.refresh_history(state);
                }
                KeyCode::Left => state.input.left(),
                KeyCode::Right => state.input.right(),
                KeyCode::Home => state.input.home(),
                KeyCode::End => state.input.end(),
                KeyCode::Char(ch)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    state.input.insert(ch);
                    self.refresh_history(state);
                }
                _ => {}
            },
            Overlay::Sessions(state) => {
                let entries = self.filtered_sessions(&state.filter.value());
                match key.code {
                    KeyCode::Up => {
                        state.selected = state.selected.saturating_sub(1);
                    }
                    KeyCode::Down => {
                        if !entries.is_empty() {
                            state.selected = (state.selected + 1).min(entries.len() - 1);
                        }
                    }
                    // While a filter query is being typed, j/k stay literal.
                    KeyCode::Char('k') if self.vim_nav_motion(key) && state.filter.is_empty() => {
                        state.selected = state.selected.saturating_sub(1);
                    }
                    KeyCode::Char('j') if self.vim_nav_motion(key) && state.filter.is_empty() => {
                        if !entries.is_empty() {
                            state.selected = (state.selected + 1).min(entries.len() - 1);
                        }
                    }
                    KeyCode::Enter => {
                        switch_to = entries.get(state.selected).map(|meta| meta.id.clone());
                        close = true;
                    }
                    KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        delete_target = entries.get(state.selected).map(|meta| meta.id.clone());
                        close = true;
                    }
                    KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        self.overlay = None;
                        self.new_session();
                        return;
                    }
                    KeyCode::Char(ch)
                        if !key.modifiers.contains(KeyModifiers::CONTROL)
                            && !key.modifiers.contains(KeyModifiers::ALT) =>
                    {
                        state.filter.insert(ch);
                        state.selected = 0;
                    }
                    KeyCode::Backspace => {
                        state.filter.backspace();
                        state.selected = 0;
                    }
                    KeyCode::Delete => state.filter.delete(),
                    KeyCode::Left => state.filter.left(),
                    KeyCode::Right => state.filter.right(),
                    KeyCode::Home => state.filter.home(),
                    KeyCode::End => state.filter.end(),
                    _ => {}
                }
            }
            Overlay::Rail(state) => match key.code {
                KeyCode::Tab | KeyCode::Char(']') => state.tab = state.tab.next(),
                KeyCode::BackTab | KeyCode::Char('[') => state.tab = state.tab.prev(),
                KeyCode::Down if state.tab == RailTab::Agents => {
                    self.agents.move_cursor(1);
                    self.agents
                        .ensure_cursor_visible(self.agents.viewport_height);
                }
                KeyCode::Char('j') if state.tab == RailTab::Agents && self.vim_nav_motion(key) => {
                    self.agents.move_cursor(1);
                    self.agents
                        .ensure_cursor_visible(self.agents.viewport_height);
                }
                KeyCode::Up if state.tab == RailTab::Agents => {
                    self.agents.move_cursor(-1);
                    self.agents
                        .ensure_cursor_visible(self.agents.viewport_height);
                }
                KeyCode::Char('k') if state.tab == RailTab::Agents && self.vim_nav_motion(key) => {
                    self.agents.move_cursor(-1);
                    self.agents
                        .ensure_cursor_visible(self.agents.viewport_height);
                }
                KeyCode::Enter if state.tab == RailTab::Agents => {
                    self.agents.toggle_expanded();
                    self.agents
                        .ensure_cursor_visible(self.agents.viewport_height);
                }
                _ => {}
            },
            Overlay::Permissions { scroll, .. } => match key.code {
                KeyCode::Char('q') => close = true,
                KeyCode::Up => {
                    *scroll = scroll.saturating_sub(1);
                }
                KeyCode::Char('k') if self.vim_nav_motion(key) => {
                    *scroll = scroll.saturating_sub(1);
                }
                KeyCode::Down => {
                    *scroll = scroll.saturating_add(1);
                }
                KeyCode::Char('j') if self.vim_nav_motion(key) => {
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
                    KeyCode::Char('k') if self.vim_nav_motion(key) && state.input.is_empty() => {
                        state.selected = state.selected.saturating_sub(1);
                    }
                    KeyCode::Char('j') if self.vim_nav_motion(key) && state.input.is_empty() => {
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
            Overlay::PlanReview {
                scroll,
                comments,
                input,
                commenting,
                ..
            } => {
                if *commenting {
                    match key.code {
                        KeyCode::Enter => {
                            let comment = input.value().trim().to_string();
                            if !comment.is_empty() {
                                comments.push(comment);
                            }
                            input.clear();
                            *commenting = false;
                        }
                        KeyCode::Esc => {
                            input.clear();
                            *commenting = false;
                        }
                        KeyCode::Backspace => input.backspace(),
                        KeyCode::Delete => input.delete(),
                        KeyCode::Left => input.left(),
                        KeyCode::Right => input.right(),
                        KeyCode::Home => input.home(),
                        KeyCode::End => input.end(),
                        KeyCode::Char(ch)
                            if !key.modifiers.contains(KeyModifiers::CONTROL)
                                && !key.modifiers.contains(KeyModifiers::ALT) =>
                        {
                            input.insert(ch);
                        }
                        _ => {}
                    }
                } else {
                    match key.code {
                        KeyCode::Char('a') | KeyCode::Char('A') => {
                            approve_plan = true;
                            close = true;
                        }
                        KeyCode::Char('r')
                        | KeyCode::Char('R')
                        | KeyCode::Char('s')
                        | KeyCode::Char('S') => {
                            request_plan_changes = true;
                            plan_comments = comments.join("\n");
                            close = true;
                        }
                        KeyCode::Char('c') | KeyCode::Char('C') => *commenting = true,
                        KeyCode::Char('q') | KeyCode::Esc => close = true,
                        KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                        KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_add(1),
                        KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                        KeyCode::PageDown => *scroll = scroll.saturating_add(10),
                        _ => {}
                    }
                }
            }
            Overlay::Tasks { selected, scroll } => match key.code {
                KeyCode::Char('j') | KeyCode::Down => {
                    if task_len > 0 {
                        *selected = (*selected + 1).min(task_len - 1);
                        *scroll = (*selected as u16).saturating_sub(8);
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    *selected = selected.saturating_sub(1);
                    *scroll = (*selected as u16).saturating_sub(8);
                }
                KeyCode::Char('p') => {
                    if let Some(item) = self.task_items().get(*selected)
                        && let Some(action) = &item.action
                    {
                        task_pause = Some(action.clone());
                    }
                }
                KeyCode::Char('x') => {
                    if let Some(item) = self.task_items().get(*selected)
                        && let Some(action) = &item.action
                    {
                        task_stop = Some(action.clone());
                    }
                }
                KeyCode::Char('q') | KeyCode::Esc => close = true,
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::PageDown => *scroll = scroll.saturating_add(10),
                _ => {}
            },
            Overlay::WorkflowRuns {
                runs,
                selected,
                scroll,
            } => match key.code {
                KeyCode::Char('j') | KeyCode::Down => {
                    if !runs.is_empty() {
                        *selected = (*selected + 1).min(runs.len() - 1);
                        *scroll = (*selected as u16).saturating_sub(8);
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    *selected = selected.saturating_sub(1);
                    *scroll = (*selected as u16).saturating_sub(8);
                }
                KeyCode::Enter => {
                    if let Some(run) = runs.get(*selected) {
                        let report = serde_json::from_str::<serde_json::Value>(&run.report_json)
                            .ok()
                            .and_then(|value| serde_json::to_string_pretty(&value).ok())
                            .unwrap_or_else(|| run.report_json.clone());
                        workflow_report = Some((run.name.clone(), report));
                        close = true;
                    }
                }
                KeyCode::Char('q') | KeyCode::Esc => close = true,
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::PageDown => *scroll = scroll.saturating_add(10),
                _ => {}
            },
            Overlay::WorkflowReport { scroll, .. } => match key.code {
                KeyCode::Char('q') | KeyCode::Esc => close = true,
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_add(1),
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::PageDown => *scroll = scroll.saturating_add(10),
                _ => {}
            },
            Overlay::Theme(state) => match key.code {
                KeyCode::Enter => {
                    if let Some(name) = state.names.get(state.selected) {
                        theme_apply = Some(((*name).to_string(), state.colorblind));
                    }
                    close = true;
                }
                KeyCode::Up => {
                    state.selected = state.selected.saturating_sub(1);
                    self.preview_selected_theme(state);
                }
                KeyCode::Down => {
                    if !state.names.is_empty() {
                        state.selected = (state.selected + 1).min(state.names.len() - 1);
                    }
                    self.preview_selected_theme(state);
                }
                KeyCode::Char('k') if self.vim_nav_motion(key) => {
                    state.selected = state.selected.saturating_sub(1);
                    self.preview_selected_theme(state);
                }
                KeyCode::Char('j') if self.vim_nav_motion(key) => {
                    if !state.names.is_empty() {
                        state.selected = (state.selected + 1).min(state.names.len() - 1);
                    }
                    self.preview_selected_theme(state);
                }
                KeyCode::Char('c')
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    state.colorblind = !state.colorblind;
                    self.preview_selected_theme(state);
                }
                _ => {}
            },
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
                    KeyCode::Char('k') if self.vim_nav_motion(key) && picker.input.is_empty() => {
                        picker.selected = picker.selected.saturating_sub(1);
                    }
                    KeyCode::Char('j') if self.vim_nav_motion(key) && picker.input.is_empty() => {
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
                    KeyCode::Down => {
                        if len > 0 {
                            state.selected = (state.selected + 1).min(len - 1);
                        }
                    }
                    KeyCode::Char('j') if self.vim_nav_motion(key) => {
                        if len > 0 {
                            state.selected = (state.selected + 1).min(len - 1);
                        }
                    }
                    KeyCode::Up => {
                        state.selected = state.selected.saturating_sub(1);
                    }
                    KeyCode::Char('k') if self.vim_nav_motion(key) => {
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
        if let Some(id) = switch_to {
            self.switch_session(id);
        }
        if let Some(id) = delete_target {
            self.delete_session(id);
        }
        if let Some(action) = task_pause {
            match action {
                TaskAction::Workflow(id) => {
                    let paused = crate::workflows::active_workflows()
                        .into_iter()
                        .find(|run| run.id == id)
                        .is_some_and(|run| run.paused);
                    let changed = if paused {
                        crate::workflows::resume_workflow(&id)
                    } else {
                        crate::workflows::pause_workflow(&id)
                    };
                    if changed {
                        self.notify(
                            if paused {
                                "Workflow resumed"
                            } else {
                                "Workflow paused"
                            },
                            self.theme.palette.accent,
                        );
                    }
                }
                TaskAction::Process(_) => {
                    self.notify(
                        "Background processes can only be stopped",
                        self.theme.palette.warning,
                    );
                }
            }
        }
        if let Some(action) = task_stop {
            match action {
                TaskAction::Workflow(id) => {
                    crate::workflows::stop_workflow(&id);
                    self.notify("Workflow stop requested", self.theme.palette.warning);
                }
                TaskAction::Process(id) => match self.ctx.processes.stop(&id) {
                    Ok(_) => self.notify("Process stopped", self.theme.palette.success),
                    Err(err) => self.notify(format!("{err:#}"), self.theme.palette.error),
                },
            }
        }
        if approve_plan {
            self.send(AgentCommand::ApprovePlan);
            self.notify(
                "Plan approved; switching to Build",
                self.theme.palette.success,
            );
        }
        if request_plan_changes {
            let comments = if plan_comments.trim().is_empty() {
                "Please revise the plan and resubmit it for review.".to_string()
            } else {
                plan_comments
            };
            self.send(AgentCommand::RequestPlanChanges(comments));
            self.notify("Requested plan changes", self.theme.palette.warning);
        }
        if let Some((title, report)) = workflow_report {
            self.overlay = Some(Overlay::WorkflowReport {
                title,
                report,
                scroll: 0,
            });
        }
        if let Some(action) = action {
            self.perform_action(action);
        }
        if let Some((name, colorblind)) = theme_apply {
            self.theme = self.theme_for(&name, colorblind);
            self.config.general.theme = name.clone();
            self.config.tui.colorblind_diff = colorblind;
            match self.persist_theme(&name, colorblind) {
                Ok(()) => self.notify(
                    format!("Theme: {}", self.theme.name),
                    self.theme.palette.accent,
                ),
                Err(err) => self.notify(
                    format!("Theme: {} (could not save: {err})", self.theme.name),
                    self.theme.palette.warning,
                ),
            }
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

    fn open_history(&mut self) {
        if self.prompt_history.is_empty() {
            // Fall back to the legacy cycling behaviour when there is nothing
            // to search.
            self.cycle_history();
            return;
        }
        let matches = history_matches(&self.prompt_history, "");
        self.overlay = Some(Overlay::History(HistoryState {
            input: TextInput::new(),
            matches,
            selected: 0,
        }));
        self.dirty = true;
    }

    fn refresh_history(&self, state: &mut HistoryState) {
        state.matches = history_matches(&self.prompt_history, &state.input.value());
        state.selected = state.selected.min(state.matches.len().saturating_sub(1));
    }

    fn insert_history(&mut self, state: &HistoryState) {
        if let Some(prompt) = state.matches.get(state.selected).cloned() {
            self.input.set(prompt);
            self.history_cursor = None;
        }
    }

    /// `Ctrl+S`: save a non-empty draft, or cycle saved drafts on an empty (or
    /// unchanged restored) composer.
    fn stash_or_cycle(&mut self) {
        let value = self.input.value();
        let restored = self
            .stash_cursor
            .and_then(|index| self.stash.get(index))
            .is_some_and(|entry| entry == &value);
        if value.trim().is_empty() || restored {
            self.cycle_stash();
            return;
        }
        self.stash.push_front(value);
        let mut seen = std::collections::HashSet::new();
        self.stash.retain(|entry| seen.insert(entry.clone()));
        while self.stash.len() > 5 {
            self.stash.pop_back();
        }
        self.stash_cursor = None;
        self.input.clear();
        self.notify(
            format!("Stashed draft ({} saved)", self.stash.len()),
            self.theme.palette.accent,
        );
    }

    fn cycle_stash(&mut self) {
        if self.stash.is_empty() {
            self.notify(
                "Stash is empty — Ctrl+S saves a draft",
                self.theme.palette.dim,
            );
            return;
        }
        let len = self.stash.len();
        let next = match self.stash_cursor {
            Some(index) => (index + 1) % len,
            None => 0,
        };
        self.stash_cursor = Some(next);
        let text = self.stash[next].clone();
        self.input.set(text);
        self.notify(
            format!("Stash {}/{}", next + 1, len),
            self.theme.palette.accent,
        );
    }

    /// `Ctrl+Enter` while busy with an empty composer and queued work steers:
    /// stop the running turn so `TurnFinished` dispatches the queue head.
    fn steer(&mut self) -> bool {
        if !(self.busy && self.input.is_empty() && !self.queue.is_empty()) {
            return false;
        }
        self.interrupt
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.status_text = "steering".to_string();
        self.notify("Steering…", self.theme.palette.warning);
        true
    }

    fn request_editor(&mut self) {
        self.pending_editor = true;
        self.dirty = true;
    }

    fn run_pending_editor(&mut self, terminal: &mut Terminal<CrosstermBackend<Stdout>>) {
        let draft = self.input.value();
        let command = EditorCommand::from_env();
        let outcome = match self.suspend_terminal(terminal) {
            Ok(()) => editor_flow(&draft, &command, &ProcessEditor),
            Err(err) => EditorOutcome::Failed(format!("cannot suspend terminal: {err}")),
        };
        let resumed = self.resume_terminal(terminal);
        match outcome {
            EditorOutcome::Replaced(text) => {
                self.input.set(text);
                self.notify("Draft updated from editor", self.theme.palette.success);
            }
            EditorOutcome::Cancelled => {
                self.notify("Editor closed — draft unchanged", self.theme.palette.dim);
            }
            EditorOutcome::Failed(err) => {
                self.notify(format!("Editor failed: {err}"), self.theme.palette.error);
            }
        }
        if let Err(err) = resumed {
            self.notify(
                format!("Terminal restore failed: {err}"),
                self.theme.palette.error,
            );
        }
        self.stash_cursor = None;
        self.last_input = Instant::now();
        self.dirty = true;
    }

    fn suspend_terminal(
        &self,
        terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    ) -> std::io::Result<()> {
        disable_raw_mode()?;
        let mut out = std::io::stdout();
        if self.keyboard_enhanced {
            execute!(out, PopKeyboardEnhancementFlags)?;
        }
        if self.config.tui.mouse {
            execute!(out, DisableMouseCapture)?;
        }
        execute!(out, DisableBracketedPaste, LeaveAlternateScreen)?;
        terminal.show_cursor()?;
        Ok(())
    }

    fn resume_terminal(
        &self,
        terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    ) -> std::io::Result<()> {
        enable_raw_mode()?;
        let mut out = std::io::stdout();
        execute!(out, EnterAlternateScreen, EnableBracketedPaste)?;
        if self.config.tui.mouse {
            execute!(out, EnableMouseCapture)?;
        }
        if self.keyboard_enhanced {
            execute!(
                out,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
        }
        terminal.clear()?;
        Ok(())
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
        let original = self.input.value();
        let value = self.input.take();
        let value = self.expand_pastes(value);
        let mut value = value.trim().to_string();
        if value.is_empty() {
            return;
        }
        if self.pending_hydration {
            self.input.set(value);
            self.notify("Restoring session… one moment", self.theme.palette.warning);
            return;
        }
        if !value.starts_with('/') && !value.starts_with('!') {
            match expand_mention_ranges(&self.ctx.cwd, &value) {
                Ok(expanded) => value = expanded,
                Err(err) => {
                    self.input.set(original);
                    self.notify(
                        format!("Mention range failed: {err}"),
                        self.theme.palette.warning,
                    );
                    return;
                }
            }
        }
        if self.busy {
            if value.starts_with('/') || value.starts_with('!') {
                self.input.set(value);
                self.notify(
                    "Commands are unavailable while a turn is running",
                    self.theme.palette.warning,
                );
                return;
            }
            if self.config.tui.queue {
                self.queue.push_back(QueuedPrompt {
                    text: value,
                    queued_at: now_epoch(),
                });
                self.status_text = format!("{} queued", self.queue.len());
                self.notify(
                    format!("Queued — {} waiting", self.queue.len()),
                    self.theme.palette.accent,
                );
                return;
            }
            self.input.set(value);
            self.notify(
                "Wait for the current turn to finish",
                self.theme.palette.warning,
            );
            return;
        }
        self.last_prompt = Some(value.clone());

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
            self.turn_tools = 0;
            self.turn_files = 0;
            self.status_text = "running shell".to_string();
            self.send(AgentCommand::LocalShell(command.trim().to_string()));
            return;
        }
        if value == "/help" || value == "/?" {
            self.overlay = Some(Overlay::Help { scroll: 0 });
            return;
        }
        if value == "/workflows" || value == "/runs" {
            self.open_workflow_runs();
            return;
        }
        if value == "/tasks" {
            self.overlay = Some(Overlay::Tasks {
                selected: 0,
                scroll: 0,
            });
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
        if value == "/provider" || value.starts_with("/provider ") {
            let name = value.strip_prefix("/provider").map(str::trim).unwrap_or("");
            if name.is_empty() {
                let names = self.switchable_providers();
                self.chat.push_info(format!(
                    "Providers: {}\nCurrent: {} / {}\nUsage: /provider <name>",
                    names.join(", "),
                    self.provider,
                    self.model
                ));
            } else if !self.provider_known(name) {
                self.notify(
                    format!("Unknown provider '{name}' (try /provider for the list)"),
                    self.theme.palette.warning,
                );
            } else if self.busy {
                self.notify(
                    "Wait for the current turn to finish",
                    self.theme.palette.warning,
                );
            } else {
                self.send(AgentCommand::SetProvider(name.to_string()));
                self.notify(
                    format!("Switching provider to {name}…"),
                    self.theme.palette.accent,
                );
            }
            return;
        }
        if value.trim_end() == "/rewind" || value.starts_with("/rewind ") {
            let count = value
                .strip_prefix("/rewind")
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .and_then(|text| text.parse::<usize>().ok())
                .unwrap_or(1)
                .clamp(1, 10);
            self.chat.push_user(format!("/rewind {count}"));
            self.status_text = "rewinding".to_string();
            self.send(AgentCommand::Rewind(count));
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
        if let Some(note) = value.strip_prefix("/remember ") {
            if note.trim().is_empty() {
                self.notify("Usage: /remember <note>", self.theme.palette.warning);
            } else {
                self.chat.push_user(value.clone());
                self.send(AgentCommand::Remember(note.trim().to_string()));
            }
            return;
        }
        if value == "/dream" || value == "/flush" {
            self.chat.push_user(value.clone());
            self.send(AgentCommand::Dream);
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
                        status: fork.status.clone(),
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
                self.open_theme_picker();
            } else {
                let key = name.trim().to_ascii_lowercase();
                if key != "auto" && !Theme::available().contains(&key.as_str()) {
                    self.notify(
                        format!("Unknown theme '{name}' (try /theme)"),
                        self.theme.palette.warning,
                    );
                    return;
                }
                let colorblind = self.config.tui.colorblind_diff;
                self.theme = self.theme_for(&key, colorblind);
                self.config.general.theme = key.clone();
                match self.persist_theme(&key, colorblind) {
                    Ok(()) => self.chat.push_info(format!("Theme: {}", self.theme.name)),
                    Err(err) => self.notify(
                        format!("Theme: {} (could not save: {err})", self.theme.name),
                        self.theme.palette.warning,
                    ),
                }
            }
            return;
        }
        if value == "/density" || value.starts_with("/density ") {
            let next = self.config.tui.tool_density.next();
            self.config.tui.tool_density = next;
            self.chat.set_tool_density(next);
            self.chat.invalidate_transcript();
            self.notify(format!("Tool density: {next}"), self.theme.palette.accent);
            return;
        }
        if value == "/permissions" || value == "/perms" {
            self.open_permissions();
            return;
        }
        if value == "/copy" {
            let transcript = self.chat.transcript_text(&self.tools);
            self.copy_text(&transcript);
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
            self.open_search(query);
            return;
        }
        if value == "/editor" {
            self.request_editor();
            return;
        }
        if value == "/stash" || value.starts_with("/stash ") {
            let argument = value.strip_prefix("/stash").map(str::trim).unwrap_or("");
            if argument.is_empty() {
                if self.stash.is_empty() {
                    self.notify(
                        "Stash is empty — Ctrl+S saves a draft",
                        self.theme.palette.dim,
                    );
                } else {
                    let listing = self
                        .stash
                        .iter()
                        .enumerate()
                        .map(|(index, draft)| {
                            format!(
                                "  {}. {}",
                                index + 1,
                                truncate_chars(&draft.replace('\n', " "), 80)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.chat.push_info(format!(
                        "Stashed drafts (most recent first):\n{listing}\nRestore with /stash <n>"
                    ));
                }
            } else {
                match argument.parse::<usize>() {
                    Ok(index) if index >= 1 && index <= self.stash.len() => {
                        self.stash_cursor = Some(index - 1);
                        self.input.set(self.stash[index - 1].clone());
                        self.notify(format!("Restored stash {index}"), self.theme.palette.accent);
                    }
                    _ => self.notify(
                        format!("Usage: /stash <1..{}>", self.stash.len()),
                        self.theme.palette.warning,
                    ),
                }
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
        if value == "/rename" {
            self.notify("Usage: /rename <title>", self.theme.palette.warning);
            return;
        }
        if let Some(title) = value.strip_prefix("/rename ") {
            let title = title.trim();
            if title.is_empty() {
                self.notify("Usage: /rename <title>", self.theme.palette.warning);
                return;
            }
            if let Some(store) = &self.store {
                let turns = self
                    .session_meta
                    .iter()
                    .find(|meta| meta.id == self.current_session)
                    .map(|meta| meta.turns)
                    .unwrap_or(0);
                if let Err(err) = store.update_session_meta(&self.current_session, title, turns) {
                    self.error(format!("cannot rename session: {err:#}"));
                    return;
                }
            }
            if let Some(meta) = self
                .session_meta
                .iter_mut()
                .find(|meta| meta.id == self.current_session)
            {
                meta.title = title.to_string();
            }
            self.notify("Session renamed", self.theme.palette.success);
            return;
        }
        if value == "/agent" {
            let summary = self
                .ctx
                .agents
                .lock()
                .map(|agents| agents.summary())
                .unwrap_or_else(|_| "Agents unavailable.".to_string());
            self.chat
                .push_info(format!("Agents (active: {})\n{summary}", self.active_agent));
            return;
        }
        if let Some(rest) = value.strip_prefix("/agent ") {
            match rest.trim() {
                "next" => self.cycle_agent(true),
                "prev" | "previous" => self.cycle_agent(false),
                name => self.send(AgentCommand::SetAgent(name.to_string())),
            }
            return;
        }
        if value == "/mode" {
            self.toggle_ui_mode();
            return;
        }
        if let Some(rest) = value.strip_prefix("/mode ") {
            match rest.trim().to_ascii_lowercase().as_str() {
                "plan" => self.set_ui_mode(UiMode::Plan),
                "build" => self.set_ui_mode(UiMode::Build),
                other => self.notify(
                    format!("Unknown mode '{other}' (use plan or build)"),
                    self.theme.palette.warning,
                ),
            }
            return;
        }
        if value == "/continue" {
            let prompt =
                "Continue from where you left off. Do not repeat completed work.".to_string();
            self.record_prompt(&prompt);
            self.chat.push_user(&prompt);
            self.chat_insert = false;
            self.busy = true;
            self.turn_started = Some(Instant::now());
            self.turn_tools = 0;
            self.turn_files = 0;
            self.status_text = "continuing".to_string();
            self.send(AgentCommand::Submit(prompt));
            return;
        }
        if let Some((skill, arguments)) = self.skills.lookup(&value) {
            let name = skill.name.clone();
            self.record_prompt(&value);
            self.chat.push_user(value.clone());
            self.chat_insert = false;
            self.busy = true;
            self.turn_started = Some(Instant::now());
            self.turn_tools = 0;
            self.turn_files = 0;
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
            self.turn_tools = 0;
            self.turn_files = 0;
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
        self.turn_tools = 0;
        self.turn_files = 0;
        self.status_text = "thinking".to_string();
        self.send(AgentCommand::Submit(value));
    }

    fn set_ui_mode(&mut self, mode: UiMode) {
        if self.busy {
            self.notify(
                "Wait for the current turn to finish",
                self.theme.palette.warning,
            );
            return;
        }
        if self.ui_mode == mode {
            return;
        }
        self.ui_mode = mode;
        self.send(AgentCommand::SetAgent(mode.agent_name().to_string()));
        if mode == UiMode::Build {
            let build_mode = match self.config.general.approval_mode {
                ApprovalMode::Plan | ApprovalMode::DontAsk => ApprovalMode::AutoEdit,
                mode => mode,
            };
            self.send(AgentCommand::SetMode(build_mode));
        }
        self.focus_pane(Focus::Chat, true);
        self.notify(
            format!("{} · {}", mode.label(), mode.describe()),
            mode.color(&self.theme),
        );
    }

    fn toggle_ui_mode(&mut self) {
        let next = match self.ui_mode {
            UiMode::Plan => UiMode::Build,
            UiMode::Build => UiMode::Plan,
        };
        self.set_ui_mode(next);
    }

    fn cycle_agent(&mut self, forward: bool) {
        if self.busy {
            self.notify(
                "Wait for the current turn to finish",
                self.theme.palette.warning,
            );
            return;
        }
        let next = self
            .ctx
            .agents
            .lock()
            .ok()
            .and_then(|agents| agents.next_primary(&self.active_agent, forward));
        match next {
            Some(name) => self.send(AgentCommand::SetAgent(name)),
            None => self.notify("No primary agents", self.theme.palette.warning),
        }
    }

    fn task_items(&self) -> Vec<TaskItem> {
        let mut items = Vec::new();
        for entry in &self.agents.entries {
            items.push(TaskItem {
                group: "Subagents",
                label: format!(
                    "{:?} · {}{}",
                    entry.state,
                    entry.description,
                    entry
                        .message
                        .as_deref()
                        .map(|message| format!(" · {message}"))
                        .unwrap_or_default()
                ),
                action: None,
            });
        }
        for process in self.ctx.processes.list() {
            items.push(TaskItem {
                group: "Background / monitors",
                label: format!(
                    "{} · {}{}",
                    process.status.label(),
                    process.command,
                    process
                        .description
                        .as_deref()
                        .map(|description| format!(" · {description}"))
                        .unwrap_or_default()
                ),
                action: Some(TaskAction::Process(process.id)),
            });
        }
        for workflow in crate::workflows::active_workflows() {
            items.push(TaskItem {
                group: "Workflows",
                label: format!(
                    "{} · {}{}",
                    workflow.name,
                    if workflow.stopped {
                        "stopped"
                    } else if workflow.paused {
                        "paused"
                    } else {
                        "running"
                    },
                    if workflow.paused { " · p resume" } else { "" }
                ),
                action: Some(TaskAction::Workflow(workflow.id)),
            });
        }
        items
    }

    fn open_workflow_runs(&mut self) {
        let Some(store) = &self.store else {
            self.notify(
                "Workflow runs require durable state",
                self.theme.palette.warning,
            );
            return;
        };
        match store.list_workflow_runs(50) {
            Ok(runs) => {
                self.overlay = Some(Overlay::WorkflowRuns {
                    runs,
                    selected: 0,
                    scroll: 0,
                });
            }
            Err(err) => self.notify(format!("{err:#}"), self.theme.palette.error),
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
        let cached = self.cached_groups.clone();
        self.overlay = Some(Overlay::Models(ModelPicker {
            entries: Vec::new(),
            errors: Vec::new(),
            input: TextInput::new(),
            selected: 0,
            loading: cached.is_none(),
            current_provider: self.provider.clone(),
            current_model: self.model.clone(),
        }));
        match cached {
            Some(groups) => {
                self.apply_model_groups(self.provider.clone(), self.model.clone(), groups);
            }
            None => self.send(AgentCommand::ListAllModels),
        }
    }

    fn open_palette(&mut self) {
        self.overlay = Some(Overlay::Palette(PaletteState {
            input: TextInput::new(),
            selected: 0,
        }));
    }

    /// True when color is suppressed by environment or config.
    fn plain_active(&self) -> bool {
        std::env::var_os("PALICODE_PLAIN").is_some()
            || self.config.tui.color == crate::config::ColorMode::Never
            || std::env::var_os("NO_COLOR").is_some()
    }

    /// Resolve a previewed theme while keeping the active glyph set and the
    /// current colorblind choice. Plain mode always wins.
    fn theme_for(&self, name: &str, colorblind: bool) -> Theme {
        resolve_theme(name, self.theme.glyphs, self.plain_active(), colorblind)
    }

    fn open_theme_picker(&mut self) {
        let names: Vec<&'static str> = std::iter::once("auto")
            .chain(Theme::available().iter().copied())
            .collect();
        let current_name = self.config.general.theme.trim().to_ascii_lowercase();
        let selected = names
            .iter()
            .position(|name| *name == current_name.as_str())
            .or_else(|| names.iter().position(|name| *name == self.theme.name))
            .unwrap_or(0);
        self.overlay = Some(Overlay::Theme(ThemePickerState {
            names,
            selected,
            current_name,
            original_theme: Box::new(self.theme),
            original_colorblind: self.config.tui.colorblind_diff,
            colorblind: self.config.tui.colorblind_diff,
        }));
        self.dirty = true;
    }

    fn preview_selected_theme(&mut self, state: &ThemePickerState) {
        if let Some(name) = state.names.get(state.selected) {
            self.theme = self.theme_for(name, state.colorblind);
            self.dirty = true;
        }
    }

    /// Write `[general] theme` and `[tui] colorblind_diff` through the
    /// comment-preserving config updater. Runtime state is applied separately.
    fn persist_theme(&self, name: &str, colorblind: bool) -> Result<(), String> {
        let previous = std::fs::read_to_string(&self.config_path).unwrap_or_default();
        let mut updated =
            crate::config::set_toml_value(&previous, "general", "theme", &format!("\"{name}\""));
        updated = crate::config::set_tui_bool(&updated, "colorblind_diff", colorblind);
        if let Some(parent) = self.config_path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        std::fs::write(&self.config_path, updated).map_err(|err| err.to_string())
    }

    fn open_session_list(&mut self) {
        let selected = self
            .session_meta
            .iter()
            .position(|meta| meta.id == self.current_session)
            .unwrap_or(0);
        self.overlay = Some(Overlay::Sessions(SessionListState {
            selected,
            filter: TextInput::new(),
        }));
    }

    fn open_rail(&mut self, tab: RailTab) {
        self.overlay = Some(Overlay::Rail(RailState { tab }));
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
        // Closing a theme picker without Enter is a cancel: restore the theme
        // and colorblind flag that were active when it opened.
        if let Some(Overlay::Theme(state)) = &self.overlay {
            let theme = *state.original_theme;
            let colorblind = state.original_colorblind;
            self.theme = theme;
            self.config.tui.colorblind_diff = colorblind;
            self.dirty = true;
        }
        self.overlay = None;
    }

    fn open_search(&mut self, initial: &str) {
        let restore_scroll = self.chat.scroll;
        let restore_auto_scroll = self.chat.auto_scroll;
        let input = TextInput::with_value(initial);
        let mut state = SearchState {
            input,
            matches: Vec::new(),
            selected: 0,
            restore_scroll,
            restore_auto_scroll,
        };
        if initial.trim().is_empty() {
            self.chat.run_search("");
        } else {
            self.last_search = Some(initial.to_string());
            self.refresh_search_overlay(&mut state);
        }
        self.overlay = Some(Overlay::Search(state));
        self.dirty = true;
    }

    fn close_search(&mut self, keep_highlight: bool) {
        if let Some(Overlay::Search(state)) = self.overlay.take() {
            self.chat
                .restore_scroll(state.restore_scroll, state.restore_auto_scroll);
            if !keep_highlight {
                self.chat.clear_search_highlight();
            }
        }
        self.dirty = true;
    }

    fn refresh_search_overlay(&mut self, state: &mut SearchState) {
        let query = state.input.value();
        let matches = self.chat.run_search(&query);
        state.matches = matches
            .into_iter()
            .map(|(line, preview)| SearchMatch { line, preview })
            .collect();
        state.selected = 0;
        self.last_search = Some(query);
        if let Some(first) = state.matches.first() {
            self.chat.set_search_active(0);
            self.chat.scroll_to_line(first.line);
        } else {
            self.chat.clear_search_highlight();
        }
    }

    fn commit_search_selection(&mut self, state: &SearchState) {
        if let Some(entry) = state.matches.get(state.selected) {
            self.chat.set_search_active(state.selected);
            self.chat.scroll_to_line(entry.line);
            self.last_search = Some(state.input.value());
        }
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
        self.last_search = None;
        self.chat.invalidate_transcript();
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
        }
        self.send(AgentCommand::ClearHistory);
        self.main_view = MainView::Chat;
        self.focus_pane(Focus::Chat, true);
        self.notify("Conversation cleared", self.theme.palette.dim);
        self.status_text = "ready".to_string();
    }

    pub fn shutdown(&mut self) {
        self.save_session_ui();
        let title = self.current_session_title();
        let turns = self
            .session_meta
            .iter()
            .find(|meta| meta.id == self.current_session)
            .map(|meta| meta.turns)
            .unwrap_or(0);
        if let Some(store) = &self.store {
            let _ = store.update_session_meta(&self.current_session, &title, turns);
            let _ = store.set_status(&self.current_session, SESSION_IDLE);
        }
        if self.config.general.handoff_on_exit
            && self
                .chat
                .items
                .iter()
                .any(|item| matches!(item, ChatItem::User(_)))
            && let Err(err) = self.write_handoff()
        {
            eprintln!("warning: cannot write HANDOFF.md: {err:#}");
        }
    }

    fn write_handoff(&self) -> Result<()> {
        let goal = self
            .chat
            .items
            .iter()
            .find_map(|item| match item {
                ChatItem::User(text) => Some(text.clone()),
                _ => None,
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

    fn stash_current_state(&mut self) {
        let state = SessionUiState {
            chat: std::mem::replace(&mut self.chat, ChatState::new()),
            tools: std::mem::take(&mut self.tools),
            diff: std::mem::replace(&mut self.diff, DiffPane::new()),
            agents: std::mem::replace(&mut self.agents, AgentPane::new()),
            tokens_in: self.tokens_in,
            tokens_out: self.tokens_out,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
            draft: self.input.take(),
            queue: self.queue.iter().cloned().collect(),
            stash: self.stash.clone(),
        };
        self.session_states
            .insert(self.current_session.clone(), state);
    }

    fn install_ui_state(&mut self, state: SessionUiState) {
        self.chat = state.chat;
        self.tools = state.tools;
        self.diff = state.diff;
        self.agents = state.agents;
        self.tokens_in = state.tokens_in;
        self.tokens_out = state.tokens_out;
        self.cache_read = state.cache_read;
        self.cache_write = state.cache_write;
        self.input.set(state.draft);
        self.queue = state.queue.into_iter().collect();
        self.stash = state.stash;
        self.stash_cursor = None;
        self.chat.tail_lines = self.config.tui.tool_tail_lines as usize;
        self.chat.tool_density = self.config.tui.tool_density;
        self.chat.code_wrap = self.config.tui.code_wrap;
    }

    fn session_ui_record(&self) -> SessionUiRecord {
        SessionUiRecord {
            draft: self.input.value(),
            queue: self
                .queue
                .iter()
                .map(|prompt| QueuedPromptRecord {
                    text: prompt.text.clone(),
                    queued_at: prompt.queued_at,
                })
                .collect(),
            stash: self.stash.iter().cloned().collect(),
        }
    }

    fn save_session_ui(&self) {
        if let Some(store) = &self.store {
            let _ = store.save_session_ui(&self.current_session, &self.session_ui_record());
        }
    }

    fn persisted_session_ui(&self, id: &str) -> SessionUiRecord {
        self.store
            .as_ref()
            .and_then(|store| store.load_session_ui(id).ok().flatten())
            .unwrap_or_default()
    }

    /// Apply persisted composer state after hydration without clobbering text
    /// the user has already started typing.
    fn load_current_session_ui(&mut self) {
        let record = self.persisted_session_ui(&self.current_session);
        if record == SessionUiRecord::default() {
            return;
        }
        if self.input.is_empty() {
            self.input.set(record.draft);
        }
        if self.queue.is_empty() {
            self.queue = record
                .queue
                .into_iter()
                .map(|prompt| QueuedPrompt {
                    text: prompt.text,
                    queued_at: prompt.queued_at,
                })
                .collect();
        }
        if self.stash.is_empty() {
            self.stash = record.stash.into_iter().collect();
        }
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
        self.save_session_ui();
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
            status: SESSION_ACTIVE.to_string(),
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
        self.save_session_ui();
        self.stash_current_state();
        if !self.session_states.contains_key(&id)
            && let Some(store) = &self.store
            && let Ok(messages) = store.load_messages(&id)
        {
            let (chat, tools) = ChatState::restore(&messages);
            let persisted = self.persisted_session_ui(&id);
            self.session_states.insert(
                id.clone(),
                SessionUiState {
                    chat,
                    tools,
                    diff: DiffPane::new(),
                    agents: AgentPane::new(),
                    tokens_in: 0,
                    tokens_out: 0,
                    cache_read: 0,
                    cache_write: 0,
                    draft: persisted.draft,
                    queue: persisted
                        .queue
                        .into_iter()
                        .map(|prompt| QueuedPrompt {
                            text: prompt.text,
                            queued_at: prompt.queued_at,
                        })
                        .collect(),
                    stash: persisted.stash.into_iter().collect(),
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
        if self.config.tui.layout == crate::config::LayoutMode::Panes {
            match focus {
                Focus::Sessions if self.viewport.width < PANES_SIDEBAR_BREAKPOINT => {
                    self.open_session_list();
                    return;
                }
                Focus::Agents if self.viewport.width < PANES_RAIL_BREAKPOINT => {
                    self.open_rail(self.rail_tab);
                    return;
                }
                _ => {}
            }
        }
        if focus == Focus::Sessions {
            self.show_sidebar = true;
        }
        if focus == Focus::Agents {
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
            Action::PickModel => self.open_models(),
            Action::Settings => self.open_settings(),
            Action::Sessions => self.focus_sessions(),
            Action::NewSession => self.new_session(),
            Action::Focus(focus) => {
                if self.config.tui.layout == crate::config::LayoutMode::Focus {
                    match focus {
                        Focus::Sessions => self.open_session_list(),
                        Focus::Agents => self.open_rail(RailTab::Agents),
                        Focus::Diff => self.main_view = MainView::Diff,
                        Focus::Chat => {
                            self.main_view = MainView::Chat;
                            self.focus_pane(Focus::Chat, true);
                        }
                    }
                } else {
                    self.focus_pane(focus, focus == Focus::Chat);
                }
            }
            Action::ToolLog => self.open_tools(),
            Action::ToggleDiffMode => {
                self.diff.toggle_mode();
                self.notify("Diff mode toggled", self.theme.palette.dim);
            }
            Action::PickTheme => self.open_theme_picker(),
            Action::ToggleTheme => {
                self.theme.toggle();
                if self.config.tui.colorblind_diff {
                    self.theme = self.theme.with_colorblind_diff();
                }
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
            Action::Mode(mode) => self.set_ui_mode(mode),
            Action::CustomCommand(name) | Action::Skill(name) => {
                // Focus in insert mode first: `focus_pane` overwrites
                // `chat_insert`, so setting it before this call dropped the
                // user into normal mode when the palette closed.
                self.focus_pane(Focus::Chat, true);
                self.input.set(format!("/{name} "));
                self.notify(
                    format!("Type arguments for /{name} and press Enter"),
                    self.theme.palette.dim,
                );
            }
            Action::BuiltinCommand {
                name, takes_args, ..
            } => {
                self.focus_pane(Focus::Chat, true);
                if takes_args {
                    self.input.set(format!("/{name} "));
                    self.notify(
                        format!("Type arguments for /{name} and press Enter"),
                        self.theme.palette.dim,
                    );
                } else {
                    self.input.set(format!("/{name}"));
                    self.submit_input();
                }
            }
            Action::Agent(name) => {
                if self.busy {
                    self.notify(
                        "Wait for the current turn to finish",
                        self.theme.palette.warning,
                    );
                } else {
                    self.send(AgentCommand::SetAgent(name.clone()));
                    self.notify(
                        format!("Switching agent to {name}…"),
                        self.theme.palette.accent,
                    );
                }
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
            Action::Help => self.overlay = Some(Overlay::Help { scroll: 0 }),
            Action::Quit => self.should_quit = true,
        }
    }

    fn actions(&self) -> Vec<Action> {
        let mut actions = vec![
            Action::PickModel,
            Action::Settings,
            Action::Sessions,
            Action::NewSession,
            Action::Focus(Focus::Chat),
            Action::Focus(Focus::Diff),
            Action::Focus(Focus::Agents),
            Action::ToolLog,
            Action::ToggleDiffMode,
            Action::ToggleTheme,
            Action::PickTheme,
            Action::Mode(UiMode::Plan),
            Action::Mode(UiMode::Build),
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
        if let Ok(agents) = self.ctx.agents.lock() {
            for agent in agents.primary_agents() {
                if agent.name != self.active_agent {
                    actions.push(Action::Agent(agent.name.clone()));
                }
            }
        }
        for name in self.switchable_providers() {
            if name != self.provider {
                actions.push(Action::Provider(name));
            }
        }
        actions
    }

    /// Configured providers plus built-in presets that already have a usable
    /// credential (for example `opencode-go`, which reuses the stored
    /// `opencode` key).
    fn switchable_providers(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .config
            .enabled_providers()
            .map(|provider| provider.name.clone())
            .collect();
        for preset in crate::provider::presets::PRESETS {
            if preset.local || self.config.provider(preset.name).is_some() {
                continue;
            }
            if preset.to_config().has_credentials() {
                names.push(preset.name.to_string());
            }
        }
        names.sort();
        names.dedup();
        names
    }

    fn provider_known(&self, name: &str) -> bool {
        self.config.provider(name).is_some() || crate::provider::presets::get(name).is_some()
    }

    fn filtered_actions(&self, query: &str) -> Vec<Action> {
        let query = query.trim().to_ascii_lowercase();
        let mut actions = rank_actions(self.actions(), &query);
        // The palette is also the command menu: a leading slash searches the
        // builtin slash commands (`/help`, not just "help"), and a query that
        // matches no app action falls back to them (`rename`, `export`, …).
        let slash_query = query.strip_prefix('/');
        if slash_query.is_some() || actions.is_empty() {
            let needle = slash_query.unwrap_or(query.as_str());
            let commands = builtin_slash_commands()
                .into_iter()
                .filter(|(name, _, _)| needle.is_empty() || fuzzy_score(name, needle).is_some())
                .map(|(name, description, takes_args)| Action::BuiltinCommand {
                    name,
                    description,
                    takes_args,
                })
                .collect();
            actions.extend(rank_actions(commands, &query));
        }
        actions.sort_by_key(|left| std::cmp::Reverse(left.0));
        actions.into_iter().map(|(_, action)| action).collect()
    }

    pub fn set_keyboard_enhanced(&mut self, enhanced: bool) {
        self.keyboard_enhanced = enhanced;
    }

    pub fn set_interrupt_token(&mut self, token: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        self.interrupt = token;
    }

    /// True while persisted history is loading in the background.
    pub fn set_pending_hydration(&mut self, pending: bool) {
        self.pending_hydration = pending;
    }

    /// Show a quiet "connecting…" hint in the footer until the provider probe
    /// finishes.
    pub fn set_connecting(&mut self, connecting: bool) {
        self.connecting = connecting;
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

    fn copy_text(&mut self, text: &str) {
        let chars = text.chars().count();
        if let Some(helper) = crate::ui::clipboard::copy(text) {
            self.notify(
                format!("Copied {chars} chars via {helper}"),
                self.theme.palette.success,
            );
            return;
        }
        use std::io::Write;
        let encoded = crate::util::text::base64_encode(text.as_bytes());
        let sequence = format!("\x1b]52;c;{encoded}\x07");
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(sequence.as_bytes());
        let _ = stdout.flush();
        self.notify(
            format!("Copied {chars} chars with OSC 52 (terminal permitting)"),
            self.theme.palette.success,
        );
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
        crate::notify::send(
            &self.config.notifications,
            crate::notify::Event::Error,
            &text,
        );
        self.chat.push_error(&text);
        self.status_text = "error".to_string();
        self.notify(text, self.theme.palette.error);
    }

    fn apply_model_groups(
        &mut self,
        current_provider: String,
        current_model: String,
        groups: Vec<ModelGroup>,
    ) {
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

    fn on_ui_message(&mut self, message: UiMessage) {
        match message {
            UiMessage::Agent(event) => self.on_agent_event(event),
            UiMessage::Bus(event) => self.on_bus_event(event),
            UiMessage::Approval { request, reply } => {
                self.terminal_notify();
                crate::notify::send(
                    &self.config.notifications,
                    crate::notify::Event::Approval,
                    &format!("approval required: {} — {}", request.tool, request.subject),
                );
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
                self.apply_model_groups(current_provider, current_model, groups);
            }
            UiMessage::ModelsLoaded {
                provider,
                model,
                groups,
            } => {
                self.connecting = false;
                let connection_error = groups
                    .iter()
                    .find(|group| group.provider == provider)
                    .and_then(|group| group.error.clone());
                let open = matches!(self.overlay, Some(Overlay::Models(_)));
                self.cached_groups = Some(groups.clone());
                if open {
                    self.apply_model_groups(provider.clone(), model, groups);
                }
                if let Some(error) = connection_error {
                    self.status_text = format!("{provider} unavailable: {error}");
                }
                self.dirty = true;
            }
            UiMessage::Hydrated {
                messages,
                recovered,
            } => {
                self.pending_hydration = false;
                let (chat, tools) = ChatState::restore(&messages);
                self.chat = chat;
                self.tools = tools;
                if let Some(recovered) = recovered {
                    self.chat.push_info(format!(
                        "Recovered interrupted session: {recovered} (press s to switch)"
                    ));
                }
                self.load_current_session_ui();
                self.dirty = true;
            }
            UiMessage::MentionsLoaded(files) => {
                self.mention_files = files;
                if let Some(Overlay::Mentions(state)) = &mut self.overlay {
                    state.matches = filter_mentions(&self.mention_files, &state.query);
                    state.selected = state.selected.min(state.matches.len().saturating_sub(1));
                }
                self.dirty = true;
            }
            UiMessage::AgentChanged { name, model, mode } => {
                self.active_agent = name.clone();
                self.ui_mode = UiMode::from_agent(&name);
                self.model = model;
                self.mode = mode;
                self.recompute_cost();
                self.chat.push_info(format!("Agent: {name} · mode {mode}"));
                self.notify(format!("Agent: {name}"), self.theme.palette.accent);
                self.dirty = true;
            }
            UiMessage::ModelChanged { provider, model } => {
                self.provider = provider;
                self.model = model;
                self.recompute_cost();
                self.overlay = None;
                self.chat
                    .push_info(format!("Model: {} / {}", self.provider, self.model));
                self.notify("Model switched", self.theme.palette.success);
            }
            UiMessage::ProviderChanged { provider, model } => {
                self.provider = provider;
                self.model = model;
                self.recompute_cost();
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
            UiMessage::ToolProgress { id, tail } => {
                if let Some(tool) = self.tools.iter_mut().find(|tool| tool.id == id) {
                    tool.tail = tail;
                    tool.touch();
                    self.chat.invalidate_transcript();
                }
            }
            UiMessage::Error(text) => {
                if let Some(Overlay::Models(picker)) = &mut self.overlay {
                    picker.loading = false;
                }
                self.terminal_notify();
                self.error(text);
            }
            UiMessage::TurnFinished => {
                self.terminal_notify();
                let elapsed = self
                    .turn_started
                    .map(|started| started.elapsed().as_secs())
                    .unwrap_or(0);
                if self.turn_files > 0 || self.turn_tools > 0 {
                    let (added, removed) = self.diff_stat();
                    let summary = format!(
                        "turn summary: {} file(s) · +{added}/−{removed} lines · {} tool(s) · {}s",
                        self.turn_files, self.turn_tools, elapsed
                    );
                    self.chat.push_info(&summary);
                    crate::notify::send(
                        &self.config.notifications,
                        crate::notify::Event::TurnEnd,
                        &format!("{summary} · {}", self.status_text),
                    );
                }
                self.busy = false;
                self.turn_started = None;
                self.chat.end_streaming();
                if let Some(store) = &self.store
                    && let Ok(todos) = self.ctx.todos.lock()
                {
                    let _ = store.save_todos(&self.current_session, &todos);
                }
                if self.status_text != "ready" {
                    self.status_text = "ready".to_string();
                }
                self.send(AgentCommand::RefreshStatusLine);
                if let Some(next) = self.queue.pop_front() {
                    self.input.set(next.text);
                    self.submit_input();
                }
                self.save_session_ui();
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
            AgentEvent::PlanSubmitted { path, content } => {
                self.overlay = Some(Overlay::PlanReview {
                    path,
                    content,
                    comments: Vec::new(),
                    input: TextInput::default(),
                    commenting: false,
                    scroll: 0,
                });
                self.status_text = "plan review".to_string();
                self.notify(
                    "Plan ready: approve or request changes",
                    self.theme.palette.accent,
                );
            }
            AgentEvent::PlanStateChanged { state } => {
                self.status_text = format!("plan {}", state.as_str());
            }
            AgentEvent::ToolCall {
                id,
                name,
                arguments,
            } => {
                self.tools
                    .push(ToolLogEntry::new(id, name.clone(), arguments));
                let index = self.tools.len() - 1;
                self.turn_tools += 1;
                if matches!(
                    self.tools[index].summary.kind,
                    crate::ui::tool_line::ToolKind::Edit | crate::ui::tool_line::ToolKind::Write
                ) {
                    self.turn_files += 1;
                }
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
                metadata,
            } => {
                let index = self
                    .tools
                    .iter()
                    .rposition(|tool| tool.id == id && tool.output.is_empty())
                    .or_else(|| self.tools.iter().rposition(|tool| tool.id == id));
                match index {
                    Some(index) => {
                        let tool = &mut self.tools[index];
                        tool.finish(output, is_error, Some(duration_ms), metadata.exit_code);
                    }
                    None => {
                        let mut entry = ToolLogEntry::new(id, name.clone(), "");
                        entry.finish(output, is_error, Some(duration_ms), metadata.exit_code);
                        self.tools.push(entry);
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
                self.recompute_cost();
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
                    let clock = self
                        .config
                        .tui
                        .timestamps
                        .then(crate::util::text::clock_hhmm)
                        .filter(|clock| !clock.is_empty());
                    self.chat.set_assistant_stats(
                        index,
                        ReplyStats {
                            duration_ms,
                            completion_tokens,
                            estimated,
                            model,
                            clock,
                            tools: self.turn_tools,
                            files: self.turn_files,
                        },
                    );
                }
            }
            AgentEvent::StepLimit { steps } => {
                self.chat
                    .push_info(format!("step budget reached ({steps} steps)"));
            }
            AgentEvent::TurnStopped { reason } => {
                if reason.is_partial() {
                    self.chat.push_info(format!(
                        "stopped early ({}) · partial answer above · type /continue to resume",
                        reason.label()
                    ));
                    self.notify(
                        format!("stopped early: {}", reason.label()),
                        self.theme.palette.warning,
                    );
                }
            }
        }
        self.dirty = true;
    }

    fn on_bus_event(&mut self, event: Event) {
        match event {
            Event::Subagent {
                id,
                description,
                state,
                message,
            } => {
                self.agents.update(description, state, message, id);
            }
            Event::SubagentTranscript {
                id,
                description,
                lines,
                path,
            } => {
                self.agents.set_transcript(id, description, lines, path);
            }
            Event::SubagentActivity {
                id,
                description,
                line,
            } => {
                self.agents.activity(id, &description, line);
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
        self.viewport = area;
        self.text_areas.clear();
        self.transcript_area = Rect::default();
        self.sidebar_separator = None;
        self.rail_separator = None;
        frame.render_widget(
            Block::default().style(Style::default().bg(self.theme.palette.bg)),
            area,
        );

        if area.width < 50 || area.height < 14 {
            let message = Paragraph::new("Terminal too small (minimum 50×14)")
                .style(Style::default().fg(self.theme.palette.warning))
                .alignment(ratatui::layout::Alignment::Center);
            let popup = popup_rect(area, 80, 20);
            frame.render_widget(Clear, popup);
            frame.render_widget(message, popup);
            return;
        }

        match self.config.tui.layout {
            crate::config::LayoutMode::Focus => self.draw_focus(frame, area),
            crate::config::LayoutMode::Panes => self.draw_panes(frame, area),
        }
        self.render_overlays(frame);
        if self.hud {
            self.render_hud(frame);
        }
        self.render_selection(frame.buffer_mut());
    }

    fn render_hud(&self, frame: &mut Frame) {
        let snapshot = crate::trace::snapshot();
        let viewport = frame.area();
        let width = viewport.width.min(54);
        let height = viewport.height.min(8);
        if width < 20 || height < 6 {
            return;
        }
        let rect = Rect::new(
            viewport.x + viewport.width - width,
            viewport.y,
            width,
            height,
        );
        let palette = self.theme.palette;
        let lines = vec![
            Line::from(Span::styled(
                format!(" perf · up {:.0}ms ", snapshot.elapsed_ms),
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                format!(
                    " frame {:.1}ms  p95 {:.1}  max {:.1}",
                    snapshot.frame_last_ms, snapshot.frame_p95_ms, snapshot.frame_max_ms
                ),
                Style::default().fg(palette.fg),
            )),
            Line::from(Span::styled(
                format!(
                    " lines {}  cache {:.0}%",
                    snapshot.transcript_lines,
                    snapshot.cache_hit_rate_percent()
                ),
                Style::default().fg(palette.fg),
            )),
            Line::from(Span::styled(
                format!(
                    " db {:.2}ms  n={}  max {:.1}",
                    snapshot.db_last_ms, snapshot.db_count, snapshot.db_max_ms
                ),
                Style::default().fg(palette.dim),
            )),
            Line::from(Span::styled(
                format!(
                    " provider {:.0}ms  first {:.0}ms  n={}",
                    snapshot.provider_last_ms,
                    snapshot.provider_first_token_ms,
                    snapshot.provider_count
                ),
                Style::default().fg(palette.dim),
            )),
        ];
        frame.render_widget(Clear, rect);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(palette.border_focus))
            .style(Style::default().bg(palette.bg))
            .title(Span::styled(" F12 ", Style::default().fg(palette.dim)));
        frame.render_widget(Paragraph::new(lines).block(block), rect);
    }

    fn render_overlays(&mut self, frame: &mut Frame) {
        let overlay = self.overlay.take();
        if let Some(overlay) = &overlay {
            match overlay {
                Overlay::Help { scroll } => self.render_help(frame, *scroll),
                Overlay::Palette(state) => self.render_palette(frame, state),
                Overlay::Models(picker) => self.render_models(frame, picker),
                Overlay::Theme(state) => self.render_theme_picker(frame, state),
                Overlay::Tools(state) => self.render_tools(frame, state),
                Overlay::Settings(state) => self.render_settings(frame, state),
                Overlay::Permissions { text, scroll } => {
                    self.render_info(frame, "Permissions", text, *scroll)
                }
                Overlay::Mentions(state) => self.render_mentions(frame, state),
                Overlay::Commands(state) => self.render_commands(frame, state),
                Overlay::Sessions(state) => self.render_session_list(frame, state),
                Overlay::Rail(state) => self.render_rail_overlay(frame, state),
                Overlay::PlanReview {
                    path,
                    content,
                    comments,
                    input,
                    commenting,
                    scroll,
                } => self.render_plan_review(
                    frame,
                    path,
                    content,
                    comments,
                    input,
                    *commenting,
                    *scroll,
                ),
                Overlay::WorkflowRuns {
                    runs,
                    selected,
                    scroll,
                } => self.render_workflow_runs(frame, runs, *selected, *scroll),
                Overlay::WorkflowReport {
                    title,
                    report,
                    scroll,
                } => self.render_info(frame, title, report, *scroll),
                Overlay::Tasks { selected, scroll } => self.render_tasks(frame, *selected, *scroll),
                Overlay::Search(state) => self.render_search(frame, state),
                Overlay::History(state) => self.render_history(frame, state),
            }
        }
        self.overlay = overlay;
        if self.approval.is_some() {
            self.render_approval(frame);
        }
        if self.question.is_some() {
            self.render_question(frame);
        }
    }

    fn draw_focus(&mut self, frame: &mut Frame, area: Rect) {
        let rows = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .split(area);
        self.render_header(frame, rows[0]);
        match self.main_view {
            MainView::Chat => self.render_focus_chat(frame, rows[1]),
            MainView::Diff => {
                self.layout.chat = rows[1];
                self.render_diff(frame, rows[1]);
            }
        }
        self.render_footer(frame, rows[2]);
    }

    fn draw_panes(&mut self, frame: &mut Frame, area: Rect) {
        let outer = Layout::vertical([Constraint::Min(10), Constraint::Length(1)]).split(area);
        let chrome = chrome_visibility(area.width, self.show_sidebar, self.show_rail);
        let sidebar_width = pane_width(
            self.sidebar_width,
            outer[0].width,
            SIDEBAR_WIDTH_MIN,
            SIDEBAR_WIDTH_MAX,
        );
        let rail_width = pane_width(
            self.rail_width,
            outer[0].width,
            RAIL_WIDTH_MIN,
            RAIL_WIDTH_MAX,
        );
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

        // Record the 1-column separators as the only resize hit zones.
        self.sidebar_separator = if chrome.sidebar {
            columns.get(1).copied()
        } else {
            None
        };
        self.rail_separator = if chrome.rail {
            columns.get(if chrome.sidebar { 3 } else { 1 }).copied()
        } else {
            None
        };
        self.sidebar_width_effective = if chrome.sidebar {
            sessions.width
        } else {
            sidebar_width
        };
        self.rail_width_effective = if chrome.rail { rail.width } else { rail_width };

        let separator: Vec<Line> = (0..outer[0].height)
            .map(|_| {
                Line::from(Span::styled(
                    "│",
                    Style::default().fg(self.theme.palette.border),
                ))
            })
            .collect();
        for column in [self.sidebar_separator, self.rail_separator]
            .into_iter()
            .flatten()
        {
            frame.render_widget(Paragraph::new(Text::from(separator.clone())), column);
        }

        self.layout = LayoutAreas {
            sessions,
            chat: chat_area,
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
            let sections =
                Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(rail);
            self.render_rail_header(frame, sections[0], self.rail_tab);
            if self.rail_tab.is_stacked() {
                self.render_rail_stacked(frame, sections[1]);
            } else {
                self.render_rail_tab(frame, sections[1], self.rail_tab);
            }
        }
        self.render_status(frame, outer[1]);
    }

    fn render_rail_header(&self, frame: &mut Frame, area: Rect, tab: RailTab) {
        if area.height == 0 {
            return;
        }
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    format!(" {} ", tab.label()),
                    Style::default()
                        .fg(self.theme.palette.accent)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("alt+1..4 tabs", self.theme.faint()),
            ])),
            area,
        );
    }

    /// Render a single rail tab in the given area (used by the overlay and by
    /// the inline rail when Diff/Tools is selected).
    fn render_rail_tab(&mut self, frame: &mut Frame, area: Rect, tab: RailTab) {
        match tab {
            RailTab::Agents => {
                self.layout.agents = area;
                self.render_agents(frame, area);
            }
            RailTab::Todos => {
                self.layout.todos = area;
                self.render_todos(frame, area);
            }
            RailTab::Diff => self.render_diff(frame, area),
            RailTab::Tools => self.render_rail_tools(frame, area),
        }
    }

    /// Inline rail keeps the existing Todos (top) + Agents (bottom) stack.
    fn render_rail_stacked(&mut self, frame: &mut Frame, area: Rect) {
        let has_todos = self
            .ctx
            .todos
            .lock()
            .map(|todos| !todos.is_empty())
            .unwrap_or(false);
        if has_todos {
            let right = Layout::vertical([Constraint::Percentage(62), Constraint::Percentage(38)])
                .split(area);
            self.layout.todos = right[0];
            self.layout.agents = right[1];
            self.render_todos(frame, right[0]);
            self.render_agents(frame, right[1]);
        } else {
            self.layout.agents = area;
            self.render_agents(frame, area);
        }
    }

    fn render_rail_tools(&self, frame: &mut Frame, area: Rect) {
        let inner = pane(frame, area, "Tools", false, &self.theme);
        let (lines, _) = self.tool_log_lines(None, inner.width);
        frame.render_widget(Paragraph::new(Text::from(lines)), inner);
    }

    fn agent_label(&self) -> String {
        if self.active_agent.is_empty() {
            self.ui_mode.label().to_string()
        } else {
            self.active_agent.to_ascii_uppercase()
        }
    }

    fn render_header(&mut self, frame: &mut Frame, area: Rect) {
        if area.height == 0 {
            return;
        }
        let palette = self.theme.palette;
        let project = self
            .ctx
            .cwd
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.ctx.cwd.display().to_string());
        let session = truncate_chars(&self.current_session_title(), 34);
        let glyphs = self.theme.glyphs;
        let state = if self.busy {
            let stage = if self.status_text.is_empty()
                || self.status_text == "ready"
                || self.status_text == "error"
            {
                self.status_verb().to_string()
            } else {
                truncate_chars(&self.status_text, 28)
            };
            format!(
                "{} {} {}s",
                self.spinner_glyph(),
                stage,
                self.turn_started
                    .map(|t| t.elapsed().as_secs())
                    .unwrap_or(0)
            )
        } else {
            format!("{} idle", glyphs.pending)
        };
        let mode = self.ui_mode;
        let badge = format!("{} ", self.agent_label());
        let mut details = format!("{state}  {}", self.context_meter());
        let cost = self.estimated_cost();
        if cost > 0.0001 && area.width >= 70 {
            details = format!("{details}  ${cost:.2}");
        }
        if area.width >= 84 {
            details = format!("{details}  {} ", truncate_chars(&self.model, 24));
        } else {
            details.push(' ');
        }

        let left_full = if project == "palicode" {
            format!(" palicode  {}  {session}", glyphs.prompt)
        } else {
            format!(
                " palicode  {}  {project}  {}  {session}",
                glyphs.prompt, glyphs.prompt
            )
        };
        let left_short = format!(" palicode  {}  {session}", glyphs.prompt);
        let right_width = display_width(&badge) + display_width(&details);
        let left = if display_width(&left_full) + right_width + 2 <= area.width as usize {
            left_full
        } else if display_width(&left_short) + right_width + 2 <= area.width as usize {
            left_short
        } else {
            " palicode".to_string()
        };
        let used = display_width(&left) + right_width;
        let padding = (area.width as usize).saturating_sub(used);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    left,
                    Style::default().fg(palette.fg).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" ".repeat(padding)),
                Span::styled(
                    badge,
                    Style::default()
                        .fg(mode.color(&self.theme))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(details, Style::default().fg(palette.dim)),
            ])),
            area,
        );
    }

    fn render_footer(&mut self, frame: &mut Frame, area: Rect) {
        let palette = self.theme.palette;
        frame.render_widget(
            Block::default().style(Style::default().bg(palette.status_bg)),
            area,
        );
        let (mode, mode_color, hints) = if self.main_view == MainView::Diff {
            (
                "DIFF".to_string(),
                self.theme.palette.accent,
                "c chat · j/k hunk · n/N next · a/A accept · r/R reject · ? help",
            )
        } else {
            let editor = if self.chat_insert { "insert" } else { "normal" };
            let hints = if self.chat_insert {
                if self.busy {
                    "Esc stop · Enter queue · ^↵ steer · Ctrl+K commands"
                } else if self.keyboard_enhanced {
                    "Enter send · Shift+Enter newline · Ctrl+S stash · Ctrl+R history · Alt+G editor · Shift+Tab plan/build · Ctrl+F search · ? help"
                } else {
                    "Enter send · Ctrl+J newline · Ctrl+S stash · Ctrl+R history · Alt+G editor · Shift+Tab plan/build · Ctrl+F search · ? help"
                }
            } else {
                "i insert · [ ] turns · y/Y copy · Q quote · o tools · n/N search · ? help"
            };
            (editor.to_string(), self.ui_mode.color(&self.theme), hints)
        };
        let status_line = self
            .status_line
            .as_deref()
            .map(str::trim)
            .filter(|line| !line.is_empty());
        let (message, message_style) = if let Some(toast) = &self.toast {
            (
                truncate_chars(&toast.text, area.width.saturating_sub(14) as usize),
                Style::default().fg(toast.color),
            )
        } else if self.busy && !self.status_text.is_empty() && self.status_text != "ready" {
            // Providers report completion tokens only when a stream finishes, so
            // live throughput would be invented here; show honest elapsed time.
            let elapsed = self
                .turn_started
                .map(|started| format!(" · {}s", started.elapsed().as_secs()))
                .unwrap_or_default();
            (
                truncate_chars(
                    &format!(
                        "Esc stop · Enter queue · ^↵ steer · {}{elapsed}",
                        truncate_chars(&self.status_text, 32)
                    ),
                    area.width.saturating_sub(14) as usize,
                ),
                Style::default().fg(palette.accent),
            )
        } else if let Some(status_line) = status_line {
            (
                truncate_chars(status_line, area.width.saturating_sub(14) as usize),
                Style::default().fg(palette.dim),
            )
        } else {
            (
                truncate_chars(hints, area.width.saturating_sub(14) as usize),
                Style::default().fg(palette.dim),
            )
        };
        let mut spans = vec![
            Span::styled(
                format!(" {mode} "),
                Style::default().fg(mode_color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ", Style::default()),
            Span::styled(message, message_style),
        ];
        if self.pending_hydration {
            spans.push(Span::styled(
                "  restoring session… ",
                Style::default().fg(palette.warning),
            ));
        } else if self.connecting {
            spans.push(Span::styled(
                "  connecting… ",
                Style::default().fg(palette.warning),
            ));
        }
        if area.width >= 100 {
            let branch = self.git_branch.as_deref().unwrap_or("no git");
            spans.push(Span::styled(
                format!("  · {branch} "),
                Style::default().fg(palette.dim),
            ));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(palette.status_bg)),
            area,
        );
    }

    fn spinner_glyph(&self) -> &'static str {
        if self.config.tui.spinner == crate::config::SpinnerMode::None
            || self.config.tui.motion == crate::config::MotionMode::Off
        {
            self.theme.glyphs.running
        } else {
            let frames = self.theme.glyphs.spinner;
            frames[(self.spinner / 3) % frames.len()]
        }
    }

    fn status_verb(&self) -> &'static str {
        const VERBS: [&str; 10] = [
            "Thinking",
            "Pondering",
            "Noodling",
            "Brewing",
            "Tracing",
            "Sifting",
            "Drafting",
            "Compiling",
            "Weighing",
            "Charting",
        ];
        if self.config.tui.spinner == crate::config::SpinnerMode::None {
            return "Working";
        }
        if self.config.tui.spinner == crate::config::SpinnerMode::Dots {
            return "Working";
        }
        let slot = self
            .turn_started
            .map(|started| started.elapsed().as_secs() / 3)
            .unwrap_or(0) as usize;
        VERBS[slot % VERBS.len()]
    }

    fn context_percent(&self) -> u16 {
        let used = self.tokens_in.saturating_add(self.tokens_out);
        let window = crate::token::context_window_with_override(
            &self.provider,
            &self.model,
            self.config.general.context_window,
        );
        used.saturating_mul(100)
            .checked_div(window)
            .unwrap_or(0)
            .min(100) as u16
    }

    fn context_meter(&self) -> String {
        format!("{}%", self.context_percent())
    }

    fn render_focus_chat(&mut self, frame: &mut Frame, area: Rect) {
        let content = content_area(area, 100);
        self.layout.chat = content;
        self.layout.sessions = Rect::default();
        self.layout.todos = Rect::default();
        self.layout.agents = Rect::default();
        self.layout.new_session = Rect::default();
        self.layout.status = Rect::default();
        if !self.chat.has_conversation() {
            self.render_welcome(frame, content, false);
            return;
        }
        let queue_height = if self.queue.is_empty() { 0 } else { 1 };
        let input_height = self.composer_height(content.width.saturating_sub(2) as usize, false);
        let sections = Layout::vertical([
            Constraint::Length(queue_height),
            Constraint::Min(3),
            Constraint::Length(input_height),
        ])
        .split(content);
        if queue_height > 0 {
            self.render_queue_chip(frame, sections[0]);
        }
        self.layout.input = sections[2];
        let transcript = sections[1];
        self.text_areas.push(transcript);
        self.transcript_area = transcript;
        self.chat.viewport_height = transcript.height;
        let focused = self.focus == Focus::Chat;
        let lines = self.chat.build_lines(
            transcript.width.max(1),
            &self.tools,
            &self.theme,
            &self.syntax,
            &self.math,
        );
        let mut visible = self
            .chat
            .visible_lines(&lines, transcript.height, 2, &self.theme);
        if self.config.tui.motion_enabled() {
            let elapsed = self
                .turn_started
                .map(|started| started.elapsed().as_secs_f32())
                .unwrap_or(0.0);
            crate::ui::motion::decorate(&mut visible, &self.theme, self.busy, elapsed);
        }
        frame.render_widget(
            Paragraph::new(Text::from(visible)).style(self.theme.text()),
            transcript,
        );
        self.render_follow_chip(frame, transcript);
        self.render_composer(
            frame,
            sections[2],
            focused && self.chat_insert,
            if self.ui_mode == UiMode::Plan {
                "Describe the task to plan…"
            } else {
                "Ask anything, or /agent plan…"
            },
            false,
        );
    }

    fn render_queue_chip(&self, frame: &mut Frame, area: Rect) {
        if area.height == 0 || area.width < 8 {
            return;
        }
        let first = self
            .queue
            .front()
            .map(|queued| truncate_chars(&queued.text.replace('\n', " "), 54))
            .unwrap_or_default();
        let age = self
            .queue
            .front()
            .map(|queued| now_epoch().saturating_sub(queued.queued_at).max(0))
            .unwrap_or(0);
        let hint = " Ctrl+X remove · ^↵ steer ";
        let hint_width = display_width(hint) as u16;
        let left_width = area.width.saturating_sub(hint_width).max(1) as usize;
        let left = truncate_chars(
            &format!(" queue {} · {age}s · \"{first}\"", self.queue.len()),
            left_width,
        );
        let padding =
            (area.width as usize).saturating_sub(display_width(&left) + display_width(hint));
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(left, Style::default().fg(self.theme.palette.warning)),
                Span::raw(" ".repeat(padding)),
                Span::styled(hint, self.theme.faint()),
            ])),
            area,
        );
    }

    fn render_composer(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        focused: bool,
        placeholder: &str,
        boxed: bool,
    ) {
        if area.width < 4 || area.height == 0 {
            return;
        }
        if boxed {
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
            self.render_multiline_marker(frame, inner, true);
            return;
        }

        let width = area.width.saturating_sub(2) as usize;
        let (lines, cursor_line, cursor_col) = self.input_layout(width.max(1));
        let empty = self.input.is_empty();
        let prompt_style = crate::ui::motion::prompt_style(
            &self.theme,
            focused,
            self.busy && self.config.tui.motion_enabled(),
            self.turn_started
                .map(|started| started.elapsed().as_secs_f32())
                .unwrap_or(0.0),
        );
        let text_style = if empty {
            self.theme.faint()
        } else {
            self.theme.text()
        };
        let mut rendered = Vec::new();
        for (index, text) in lines.iter().take(area.height as usize).enumerate() {
            let prefix = if index == 0 {
                format!("{} ", self.theme.glyphs.prompt)
            } else {
                "  ".to_string()
            };
            let shown = if index == 0 && empty {
                truncate_chars(placeholder, width)
            } else {
                text.clone()
            };
            rendered.push(Line::from(vec![
                Span::styled(prefix, prompt_style),
                Span::styled(shown, text_style),
            ]));
        }
        while (rendered.len() as u16) < area.height {
            rendered.push(Line::from(""));
        }
        frame.render_widget(Paragraph::new(Text::from(rendered)), area);
        self.render_multiline_marker(frame, area, false);
        if focused {
            let x = area.x + 2 + cursor_col.min(width.saturating_sub(1)) as u16;
            let y = area.y + cursor_line.min(area.height.saturating_sub(1) as usize) as u16;
            frame.set_cursor_position(Position::new(x, y));
        }
    }

    fn render_multiline_marker(&self, frame: &mut Frame, area: Rect, boxed: bool) {
        if !self.input.value().contains('\n') || area.height == 0 {
            return;
        }
        let text = "[multiline]";
        let width = display_width(text) as u16;
        if area.width <= width + 1 {
            return;
        }
        let rect = Rect {
            x: area.right().saturating_sub(width),
            y: area.bottom().saturating_sub(1),
            width,
            height: 1,
        };
        let style = if boxed {
            self.theme.faint().bg(self.theme.palette.input_bg)
        } else {
            self.theme.faint()
        };
        frame.render_widget(Paragraph::new(Line::from(Span::styled(text, style))), rect);
    }

    fn render_follow_chip(&self, frame: &mut Frame, area: Rect) {
        let pending = self.chat.pending_lines();
        if pending == 0 || area.height < 2 || area.width < 18 {
            return;
        }
        let text = format!(" {pending} more below · G ");
        let width = display_width(&text) as u16;
        let rect = Rect {
            x: area.right().saturating_sub(width + 2),
            y: area.bottom().saturating_sub(1),
            width,
            height: 1,
        };
        frame.render_widget(Clear, rect);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                text,
                Style::default()
                    .fg(self.theme.palette.bg)
                    .bg(self.theme.palette.accent)
                    .add_modifier(Modifier::BOLD),
            ))),
            rect,
        );
    }

    fn filtered_sessions(&self, query: &str) -> Vec<SessionMeta> {
        let query = query.to_ascii_lowercase();
        self.session_meta
            .iter()
            .filter(|meta| query.is_empty() || meta.title.to_ascii_lowercase().contains(&query))
            .cloned()
            .collect()
    }

    fn render_session_list(&mut self, frame: &mut Frame, state: &SessionListState) {
        let popup = popup_rect(frame.area(), 62, 72);
        let inner = popup_block(frame, popup, "Sessions", &self.theme);
        let sections = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);
        let query = state.filter.value();
        let max = sections[0].width.saturating_sub(3) as usize;
        let (filter, cursor) = if query.is_empty() {
            ("filter sessions…".to_string(), 0)
        } else {
            state.filter.window(max.max(1))
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    format!(" {} ", self.theme.glyphs.prompt),
                    Style::default().fg(self.theme.palette.accent),
                ),
                Span::styled(
                    truncate_chars(&filter, max.max(1)),
                    if query.is_empty() {
                        self.theme.faint()
                    } else {
                        self.theme.text()
                    },
                ),
            ])),
            sections[0],
        );
        if !query.is_empty() {
            frame.set_cursor_position(Position::new(
                sections[0].x.saturating_add(3 + cursor as u16),
                sections[0].y,
            ));
        }
        let entries = self.filtered_sessions(&query);
        let height = sections[2].height as usize;
        let selected = state.selected.min(entries.len().saturating_sub(1));
        let offset = selected.saturating_sub(height.saturating_sub(1));
        let mut lines = Vec::new();
        for (index, meta) in entries.iter().enumerate().skip(offset).take(height) {
            let current = meta.id == self.current_session;
            let is_selected = index == selected;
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
            let dot = match meta.status.as_str() {
                "active" => self.theme.glyphs.running,
                "interrupted" => self.theme.glyphs.fail,
                _ => self.theme.glyphs.pending,
            };
            let label = format!(
                " {} {}  {}  ({}t, {when})",
                dot,
                if current { "*" } else { " " },
                meta.title,
                meta.turns
            );
            lines.push(Line::from(Span::styled(
                truncate_chars(&label, sections[2].width as usize),
                style,
            )));
        }
        if lines.is_empty() {
            lines.push(Line::from(Span::styled(
                " no matching sessions",
                self.theme.faint(),
            )));
        }
        frame.render_widget(Paragraph::new(Text::from(lines)), sections[2]);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " Ctrl+N new · Enter open · Ctrl+D delete · Esc close",
                self.theme.faint(),
            ))),
            sections[3],
        );
    }

    fn render_rail_overlay(&mut self, frame: &mut Frame, state: &RailState) {
        let popup = popup_rect(frame.area(), 72, 78);
        let inner = popup_block(frame, popup, "Rail", &self.theme);
        let sections = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(inner);
        let mut spans = Vec::new();
        for tab in RailTab::ALL {
            let style = if tab == state.tab {
                Style::default()
                    .fg(self.theme.palette.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                self.theme.faint()
            };
            spans.push(Span::styled(format!(" {} ", tab.label()), style));
        }
        spans.push(Span::styled("  [ ] / alt+1..4 switch", self.theme.faint()));
        frame.render_widget(Paragraph::new(Line::from(spans)), sections[0]);
        self.render_rail_tab(frame, sections[1], state.tab);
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
            let animate = self.config.tui.motion_enabled()
                && (self.hovered_session == Some(index)
                    || (focused && self.session_cursor == index));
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
            self.render_welcome(frame, area, true);
            return;
        }

        let input_height = self.composer_height(area.width.saturating_sub(2) as usize, true);
        let queue_height = if self.queue.is_empty() { 0 } else { 1 };
        let sections = Layout::vertical([
            Constraint::Length(queue_height),
            Constraint::Min(3),
            Constraint::Length(2),
            Constraint::Length(input_height),
        ])
        .split(area);
        if queue_height > 0 {
            self.render_queue_chip(frame, sections[0]);
        }
        self.layout.input = sections[3];
        let focused = self.focus == Focus::Chat;
        let agent = self.agent_label();
        let title = if focused && self.chat_insert {
            format!("Chat · {agent} · INSERT")
        } else if focused {
            format!("Chat · {agent} · NORMAL")
        } else if self.diff.files.is_empty() {
            format!("Chat · {agent}")
        } else {
            format!("Chat · {agent} · d: diff")
        };
        let inner = pane(frame, sections[1], &title, focused, &self.theme);
        self.text_areas.push(inner);
        self.transcript_area = inner;
        self.chat.viewport_height = inner.height;
        let lines = self.chat.build_lines(
            inner.width.max(1),
            &self.tools,
            &self.theme,
            &self.syntax,
            &self.math,
        );
        let mut visible = self
            .chat
            .visible_lines(&lines, inner.height, 2, &self.theme);
        if self.config.tui.motion_enabled() {
            let elapsed = self
                .turn_started
                .map(|started| started.elapsed().as_secs_f32())
                .unwrap_or(0.0);
            crate::ui::motion::decorate(&mut visible, &self.theme, self.busy, elapsed);
        }
        frame.render_widget(
            Paragraph::new(Text::from(visible)).style(self.theme.text()),
            inner,
        );
        self.render_composer(
            frame,
            sections[3],
            focused && self.chat_insert,
            "Ask anything, or /agent plan…",
            true,
        );
        self.render_input_meta(frame, sections[2]);
    }

    fn render_welcome(&mut self, frame: &mut Frame, area: Rect, boxed: bool) {
        let centered_width = if boxed {
            (area.width as usize * 64 / 100).max(1)
        } else {
            area.width as usize
        };
        let input_height = self.composer_height(centered_width.saturating_sub(2), boxed);
        let queue_height = if self.queue.is_empty() { 0 } else { 1 };
        let meta_height = if boxed { 2 } else { 0 };
        let rows = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(queue_height),
            Constraint::Length(meta_height),
            Constraint::Length(input_height),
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

        let verify = detected_verify(&self.ctx.cwd)
            .map(|command| format!(" · verify: {command}"))
            .unwrap_or_default();
        let caption = format!(
            "{} · {} · {}{verify}",
            self.provider,
            self.model,
            truncate_chars(&self.ctx.cwd.display().to_string(), 60)
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_chars(&caption, area.width as usize),
                self.theme.dim(),
            )))
            .alignment(ratatui::layout::Alignment::Center),
            rows[2],
        );

        if queue_height > 0 {
            self.render_queue_chip(frame, rows[3]);
        }

        let (composer_area, meta_area) = if boxed {
            let centered = Layout::horizontal([
                Constraint::Fill(1),
                Constraint::Percentage(64),
                Constraint::Fill(1),
            ])
            .split(rows[5]);
            let meta = Layout::horizontal([
                Constraint::Fill(1),
                Constraint::Percentage(64),
                Constraint::Fill(1),
            ])
            .split(rows[4]);
            (centered[1], Some(meta[1]))
        } else {
            (rows[5], None)
        };
        self.layout.input = composer_area;
        self.render_composer(
            frame,
            composer_area,
            self.focus == Focus::Chat && self.chat_insert,
            if self.ui_mode == UiMode::Plan {
                "Describe the task to plan…"
            } else {
                "Ask palicode…  (/agent plan)"
            },
            boxed,
        );
        if let Some(meta) = meta_area {
            self.render_input_meta(frame, meta);
        }
    }

    /// Added/removed line counts across the diff pane.
    fn diff_stat(&self) -> (usize, usize) {
        let mut added = 0;
        let mut removed = 0;
        for file in &self.diff.files {
            for hunk in &file.hunks {
                for line in &hunk.hunk.lines {
                    match line.kind {
                        '+' => added += 1,
                        '-' => removed += 1,
                        _ => {}
                    }
                }
            }
        }
        (added, removed)
    }

    fn recompute_cost(&mut self) {
        self.cost_usd = crate::model_catalog::estimate_cost_for(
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
        );
    }

    fn estimated_cost(&self) -> f64 {
        self.cost_usd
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

    fn render_input_meta(&self, frame: &mut Frame, meta: Rect) {
        if meta.width < 4 || meta.height < 1 {
            return;
        }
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
        let tokens = format!(
            "{} / {} tok ({}%)  ·  ${cost:.4}",
            format_tokens(used),
            format_tokens(window),
            percent
        );
        let status = self
            .status_line
            .as_deref()
            .map(|line| truncate_chars(line, meta.width as usize))
            .unwrap_or_default();
        frame.render_widget(
            Paragraph::new(Text::from(vec![
                Line::from(Span::styled(tokens, self.theme.dim())),
                Line::from(Span::styled(status, self.theme.dim())),
            ])),
            meta,
        );
    }

    fn composer_height(&self, width: usize, boxed: bool) -> u16 {
        let (lines, _, _) = self.input_layout(width.max(1));
        let height = lines.len() as u16 + if boxed { 2 } else { 1 };
        if boxed {
            height.clamp(3, 14)
        } else {
            height.clamp(1, 12)
        }
    }

    fn input_layout(&self, width: usize) -> (Vec<String>, usize, usize) {
        let width = width.max(1);
        let (logical_line, logical_col) = self.input.cursor_position();
        let mut visual = Vec::new();
        let mut cursor = (0usize, 0usize);
        for (index, line) in self.input.lines().iter().enumerate() {
            let chunks = wrap_input_line(line, width);
            if index == logical_line {
                let mut line_index = 0usize;
                let mut column = 0usize;
                for ch in line.chars().take(logical_col) {
                    let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
                    if column + ch_width > width {
                        line_index += 1;
                        column = 0;
                    }
                    column += ch_width;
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

    fn render_todos(&mut self, frame: &mut Frame, area: Rect) {
        let inner = pane(frame, area, "Todos", false, &self.theme);
        // The todo list rarely changes; only clone it when the contents differ
        // from the last snapshot instead of cloning under the mutex every frame.
        let changed = match self.ctx.todos.lock() {
            Ok(guard) => !self.todos_cached || *guard != self.todos_cache,
            Err(_) => false,
        };
        if changed {
            if let Ok(guard) = self.ctx.todos.lock() {
                self.todos_cache = guard.clone();
            }
            self.todos_cached = true;
        }
        let todos = &self.todos_cache;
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
            for todo in todos {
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
        self.text_areas.push(sections[0]);
        let lines = self
            .diff
            .build_lines(sections[0].width.max(1), &self.theme, &self.syntax);
        self.diff.viewport_height = sections[0].height;
        self.diff.ensure_hunk_visible(sections[0].height);
        let start = (self.diff.scroll as usize).min(lines.len());
        let end = (start + sections[0].height as usize).min(lines.len());
        frame.render_widget(
            Paragraph::new(Text::from(lines[start..end].to_vec())).style(self.theme.text()),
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
        self.text_areas.push(sections[0]);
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
        if area.height == 0 {
            return;
        }
        let palette = self.theme.palette;
        frame.render_widget(
            Block::default().style(Style::default().bg(palette.status_bg)),
            area,
        );

        // Panes already show the mode in the chat title, the cwd in the
        // sidebar, and token/cost under the composer: keep this bar to the
        // live busy/status message only.
        let mut spans = Vec::new();
        if self.approval.is_some() {
            spans.push(Span::styled(
                " APPROVAL REQUIRED ",
                Style::default().bg(palette.error).fg(palette.bg),
            ));
        } else if self.busy {
            spans.push(Span::styled(
                format!(
                    " {} {} ",
                    self.spinner_glyph(),
                    self.turn_started
                        .map(|started| started.elapsed().as_secs())
                        .unwrap_or(0)
                ),
                Style::default().fg(palette.accent),
            ));
        }

        let (message, message_color) = if let Some(toast) = &self.toast {
            (toast.text.as_str(), toast.color)
        } else {
            (self.status_text.as_str(), palette.dim)
        };
        let message = message.trim();
        if !message.is_empty() && !(message == "ready" && spans.is_empty()) {
            if !spans.is_empty() {
                spans.push(Span::styled("· ", Style::default().fg(palette.dim)));
            }
            spans.push(Span::styled(
                truncate_chars(message, area.width.saturating_sub(3) as usize),
                Style::default().fg(message_color),
            ));
        }
        if spans.is_empty() {
            spans.push(Span::styled(" idle ", Style::default().fg(palette.dim)));
        }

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

    fn render_tasks(&self, frame: &mut Frame, selected: usize, scroll: u16) {
        let popup = popup_rect(frame.area(), 78, 78);
        let inner = popup_block(frame, popup, "Tasks", &self.theme);
        let items = self.task_items();
        let mut lines = Vec::new();
        let groups = ["Subagents", "Background / monitors", "Workflows"];
        let mut item_index = 0usize;
        for group in groups {
            let group_items: Vec<(usize, &TaskItem)> = items
                .iter()
                .enumerate()
                .filter(|(_, item)| item.group == group)
                .collect();
            lines.push(Line::from(Span::styled(
                format!(" {group} ({})", group_items.len()),
                Style::default()
                    .fg(self.theme.palette.accent)
                    .add_modifier(Modifier::BOLD),
            )));
            if group_items.is_empty() {
                lines.push(Line::from(Span::styled("   (none)", self.theme.dim())));
                continue;
            }
            for (_, item) in group_items {
                let marker = if item_index == selected { "▶" } else { " " };
                lines.push(Line::from(Span::styled(
                    format!("{marker} {}", item.label),
                    if item_index == selected {
                        Style::default()
                            .bg(self.theme.palette.selection_bg)
                            .fg(self.theme.palette.fg)
                    } else {
                        self.theme.text()
                    },
                )));
                item_index += 1;
            }
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            " p pause/resume workflow · x stop workflow/process · j/k select · q close",
            self.theme.faint(),
        )));
        frame.render_widget(
            Paragraph::new(Text::from(lines))
                .style(self.theme.text())
                .scroll((scroll, 0)),
            inner,
        );
    }

    fn render_workflow_runs(
        &self,
        frame: &mut Frame,
        runs: &[crate::state::WorkflowRunRecord],
        selected: usize,
        scroll: u16,
    ) {
        let popup = popup_rect(frame.area(), 80, 80);
        let inner = popup_block(frame, popup, "Workflow runs", &self.theme);
        if runs.is_empty() {
            frame.render_widget(
                Paragraph::new("No workflow runs yet. Use `palicode workflow <file>`.")
                    .style(self.theme.dim()),
                inner,
            );
            return;
        }
        let mut text = String::new();
        for (index, run) in runs.iter().enumerate() {
            let marker = if index == selected { "▶" } else { " " };
            text.push_str(&format!(
                "{marker} {:<24} {:<14} agents {}/{}\n",
                run.name, run.status, run.agents_started, run.agent_budget
            ));
        }
        text.push_str("\nEnter open report · j/k select · q close");
        frame.render_widget(
            Paragraph::new(text)
                .style(self.theme.text())
                .scroll((scroll, 0)),
            inner,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn render_plan_review(
        &self,
        frame: &mut Frame,
        path: &str,
        content: &str,
        comments: &[String],
        input: &TextInput,
        commenting: bool,
        scroll: u16,
    ) {
        let popup = popup_rect(frame.area(), 85, 85);
        let inner = popup_block(frame, popup, "Plan review", &self.theme);
        let mut text = String::new();
        text.push_str(&format!("{path}\n\n"));
        text.push_str(content.trim());
        if !comments.is_empty() {
            text.push_str("\n\nComments:\n");
            for (index, comment) in comments.iter().enumerate() {
                text.push_str(&format!("  {}. {}\n", index + 1, comment));
            }
        }
        text.push_str(
            "\n\n────────────────────────────────────────────────────────────\n\
             a approve · r request changes · c comment · ↑/↓ scroll · q close\n",
        );
        if commenting {
            text.push_str(&format!("\nComment: {}", input.value()));
        }
        let paragraph = Paragraph::new(text)
            .style(self.theme.text())
            .scroll((scroll, 0))
            .wrap(Wrap { trim: false });
        frame.render_widget(paragraph, inner);
    }

    fn render_help(&self, frame: &mut Frame, scroll: u16) {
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
                "Ctrl+K palette · Ctrl+B sessions · Ctrl+E rail · Ctrl+O tools · Shift+Tab/Ctrl+P plan/build · Ctrl+C interrupt/quit · F1 help · F2 API key · F12 perf",
                &self.theme,
            ),
            help_line(
                "Chat",
                "Esc normal · i/Enter insert · Enter send · Shift+Enter (or Ctrl+J) newline · Ctrl+R history search · Ctrl+S stash/cycle · Alt+G editor · Ctrl+Enter steer (busy, empty) · Up/Down scroll · Ctrl+A/Home/End line · Ctrl+W/U delete · Alt+Left/Right word · g/G top/bottom · z thinking · [ ] turn focus · y/Y copy turn/code · Q quote · o turn tools",
                &self.theme,
            ),
            help_line(
                "Search",
                "Ctrl+F search transcript · /search <text> · Up/Down or j/k select · Enter jump · Esc restore · n/N next/previous match",
                &self.theme,
            ),
            help_line(
                "Sessions",
                "s list · n new · Enter switch · d delete · durable resume",
                &self.theme,
            ),
            help_line(
                "Diff",
                "j/k hunk · h/l file · a/A accept · r/R reject · n/N pending · C commit when reviewed · u unified/split",
                &self.theme,
            ),
            help_line(
                "Agents",
                "j/k select · live subagent status · worktree agents may mutate their copy",
                &self.theme,
            ),
            help_line(
                "Panes",
                "Alt+1..4 rail tabs · drag a separator to resize · double-click resets · Ctrl+B sidebar · Ctrl+E rail (overlay when narrow)",
                &self.theme,
            ),
            help_line(
                "Themes",
                "/theme opens the picker · Up/Down or j/k live preview · c colorblind diff · Enter apply & save · Esc cancel · /theme <name> sets directly",
                &self.theme,
            ),
            help_line(
                "Chat commands",
                "/agent [name|next|prev] · /rename <title> · /mode · /effort · /model · /provider [name] · /cost · /todos · /fork · /share · /copy · /export · /search <text> · /stash [n] · /editor · /undo · /redo · /rewind · /init · /compact [focus] · /continue · /memory merge|dismiss · /context · /permissions · /hooks · /commands · /skills · /agents · /processes · /reload · /theme [name] · /density · # note · /help",
                &self.theme,
            ),
            help_line(
                "API key",
                "F2 OpenCode API key · stored in credentials.toml with mode 0600",
                &self.theme,
            ),
            help_line("Config", &config_hint, &self.theme),
            Line::from(""),
            Line::from(Span::styled(
                "Mouse: click a turn to focus it · click a tool card to expand/collapse · click to focus panes · drag transcript/diff/agents to select and copy · wheel scrolls chat / diff / agents / pickers · Shift+drag for native selection.",
                self.theme.dim(),
            )),
            Line::from(Span::styled("Esc or ? closes this help.", self.theme.dim())),
        ];
        frame.render_widget(
            Paragraph::new(Text::from(text))
                .style(self.theme.text())
                .scroll((scroll, 0))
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
                    "  (Up/Down select · Enter insert · Esc close)",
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

    fn render_search(&self, frame: &mut Frame, state: &SearchState) {
        let popup = popup_rect(frame.area(), 64, 70);
        let inner = popup_block(frame, popup, "Search transcript", &self.theme);
        let sections = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

        let (visible, cursor_col) = state
            .input
            .window(sections[0].width.saturating_sub(3) as usize);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("> ", Style::default().fg(self.theme.palette.accent)),
                Span::styled(
                    if visible.is_empty() {
                        "search the transcript…".to_string()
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

        let height = sections[2].height as usize;
        let offset = state.selected.saturating_sub(height.saturating_sub(1));
        let lines: Vec<Line> = state
            .matches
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
                    Span::styled(format!(" line {:<6}", entry.line + 1), style),
                    Span::styled(
                        truncate_chars(
                            &entry.preview,
                            sections[2].width.saturating_sub(13) as usize,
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
        let lines = if lines.is_empty() {
            vec![Line::from(Span::styled(
                if state.input.is_empty() {
                    "  type to start searching"
                } else {
                    "  no matches"
                },
                self.theme.dim(),
            ))]
        } else {
            lines
        };
        frame.render_widget(Paragraph::new(Text::from(lines)), sections[2]);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(
                    " {} match(es) · Up/Down or j/k select · Enter jump · Esc restore",
                    state.matches.len()
                ),
                self.theme.faint(),
            ))),
            sections[3],
        );
    }

    fn render_history(&self, frame: &mut Frame, state: &HistoryState) {
        let popup = popup_rect(frame.area(), 64, 70);
        let inner = popup_block(frame, popup, "Prompt history", &self.theme);
        let sections = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

        let (visible, cursor_col) = state
            .input
            .window(sections[0].width.saturating_sub(3) as usize);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("> ", Style::default().fg(self.theme.palette.accent)),
                Span::styled(
                    if visible.is_empty() {
                        "filter prompt history…".to_string()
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

        let height = sections[2].height as usize;
        let offset = state.selected.saturating_sub(height.saturating_sub(1));
        let mut lines: Vec<Line> = state
            .matches
            .iter()
            .enumerate()
            .skip(offset)
            .take(height)
            .map(|(index, prompt)| {
                let style = if index == state.selected {
                    Style::default()
                        .bg(self.theme.palette.selection_bg)
                        .fg(self.theme.palette.fg)
                } else {
                    self.theme.text()
                };
                Line::from(Span::styled(
                    format!(
                        "  {}",
                        truncate_chars(
                            &prompt.replace('\n', " "),
                            sections[2].width.saturating_sub(3) as usize
                        )
                    ),
                    style,
                ))
            })
            .collect();
        if lines.is_empty() {
            lines.push(Line::from(Span::styled(
                if state.input.is_empty() {
                    "  no prompts yet"
                } else {
                    "  no matches"
                },
                self.theme.dim(),
            )));
        }
        frame.render_widget(Paragraph::new(Text::from(lines)), sections[2]);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(
                    " {} match(es) · Up/Down or j/k select · Enter insert · Esc cancel",
                    state.matches.len()
                ),
                self.theme.faint(),
            ))),
            sections[3],
        );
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
                        "type to filter, or / for commands…".to_string()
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

    fn render_theme_picker(&self, frame: &mut Frame, state: &ThemePickerState) {
        let popup = popup_rect(frame.area(), 64, 60);
        let inner = popup_block(frame, popup, "Themes", &self.theme);
        let sections = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner);

        let height = sections[0].height as usize;
        let offset = state.selected.saturating_sub(height.saturating_sub(1));
        let mut lines: Vec<Line> = Vec::new();
        for (index, name) in state.names.iter().enumerate().skip(offset).take(height) {
            let selected = index == state.selected;
            let style = if selected {
                Style::default()
                    .bg(self.theme.palette.selection_bg)
                    .fg(self.theme.palette.fg)
            } else {
                self.theme.text()
            };
            let marker = if *name == state.current_name.as_str() {
                " * "
            } else {
                "   "
            };
            lines.push(Line::from(vec![
                Span::styled(marker, style.fg(self.theme.palette.success)),
                Span::styled((*name).to_string(), style),
            ]));
        }
        frame.render_widget(Paragraph::new(Text::from(lines)), sections[0]);

        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(
                    "colorblind diff: {}",
                    if state.colorblind { "on" } else { "off" }
                ),
                self.theme.dim(),
            ))),
            sections[1],
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_chars(
                    "Enter save · Esc cancel · Up/Down or j/k preview · c colorblind diff",
                    sections[2].width as usize,
                ),
                self.theme.dim(),
            ))),
            sections[2],
        );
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
        let (lines, selected_line) = self.tool_log_lines(Some(state.selected), inner.width);

        let height = inner.height as usize;
        let offset = selected_line.saturating_sub(height.saturating_sub(1));
        frame.render_widget(
            Paragraph::new(Text::from(lines)).scroll((offset.min(u16::MAX as usize) as u16, 0)),
            inner,
        );
    }

    /// Build the shared tool-log line list. `selected` highlights one entry and
    /// expands it; `None` renders the compact inline rail view.
    fn tool_log_lines(&self, selected: Option<usize>, width: u16) -> (Vec<Line<'static>>, usize) {
        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut selected_line = 0usize;

        if self.tools.is_empty() {
            lines.push(Line::from(Span::styled(
                "No tool calls yet.",
                self.theme.dim(),
            )));
        }
        for (index, tool) in self.tools.iter().enumerate() {
            let is_selected = selected == Some(index);
            if is_selected {
                selected_line = lines.len();
            }
            let glyphs = self.theme.glyphs;
            let (icon, color) = if tool.output.is_empty() {
                (glyphs.fold_closed, self.theme.palette.tool)
            } else if tool.is_error {
                (glyphs.fail, self.theme.palette.error)
            } else {
                (glyphs.ok, self.theme.palette.success)
            };
            let duration = tool
                .duration_ms
                .map(|ms| format!(" ({ms} ms)"))
                .unwrap_or_default();
            let style = if is_selected {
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
            if is_selected || tool.expanded {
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
                            truncate_chars(line, width.saturating_sub(4) as usize)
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
        (lines, selected_line)
    }

    fn render_settings(&self, frame: &mut Frame, state: &SettingsState) {
        let popup = popup_rect(frame.area(), 76, 44);
        let inner = popup_block(frame, popup, "API key", &self.theme);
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
                    "After saving, use Ctrl+K -> \"Switch provider: opencode\".",
                    self.theme.dim(),
                )),
            ])),
            rows[6],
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
                "g",
                Style::default()
                    .fg(self.theme.palette.success)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" save project grant   ", self.theme.text()),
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
                let marker = if selected {
                    self.theme.glyphs.prompt
                } else {
                    " "
                };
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
                    format!("{visible}|"),
                    Style::default().fg(self.theme.palette.fg),
                ),
            ]));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled(
                "Up/Down",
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

fn content_area(area: Rect, max_width: u16) -> Rect {
    let width = area
        .width
        .saturating_sub(4)
        .min(max_width)
        .max(1)
        .min(area.width);
    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y,
        width,
        height: area.height,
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

fn step(selected: &mut usize, len: usize, delta: isize) {
    if len == 0 {
        *selected = 0;
        return;
    }
    *selected = (*selected as isize + delta).clamp(0, len as isize - 1) as usize;
}

/// Resolve a theme by name with the active glyph set, plain fallback, and
/// optional colorblind-safe diff tokens.
fn resolve_theme(name: &str, glyphs: Glyphs, plain: bool, colorblind: bool) -> Theme {
    let mut theme = Theme::from_name(name);
    if plain {
        theme = Theme::plain();
    }
    theme = theme.with_glyphs(glyphs);
    if colorblind {
        theme = theme.with_colorblind_diff();
    }
    theme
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

fn rank_actions(actions: Vec<Action>, query: &str) -> Vec<(i32, Action)> {
    actions
        .into_iter()
        .filter_map(|action| {
            let label = action.label().to_ascii_lowercase();
            fuzzy_score(&label, query).map(|score| (score, action))
        })
        .collect()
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

fn detected_verify(cwd: &std::path::Path) -> Option<&'static str> {
    if cwd.join("Cargo.toml").is_file() {
        Some("cargo test")
    } else if cwd.join("package.json").is_file() {
        Some("npm test")
    } else if cwd.join("pyproject.toml").is_file()
        || cwd.join("requirements.txt").is_file()
        || cwd.join("setup.py").is_file()
    {
        Some("pytest")
    } else if cwd.join("go.mod").is_file() {
        Some("go test ./...")
    } else {
        None
    }
}

fn git_branch(cwd: &std::path::Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!branch.is_empty() && branch != "HEAD").then_some(branch)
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

/// Panes breakpoints.
const PANES_SIDEBAR_BREAKPOINT: u16 = 100;
const PANES_RAIL_BREAKPOINT: u16 = 120;

/// Sidebar/rail width clamps.
const SIDEBAR_WIDTH_MIN: u16 = 22;
const SIDEBAR_WIDTH_MAX: u16 = 40;
const RAIL_WIDTH_MIN: u16 = 28;
const RAIL_WIDTH_MAX: u16 = 48;

/// Decide which side panes fit at the current terminal width.
///
/// This is the single source of truth for the Panes layout:
/// - ≥120: sidebar + transcript + rail
/// - 100–119: sidebar + transcript (rail lives in the Ctrl+E overlay)
/// - 80–99: transcript only (sidebar/rail live in overlays)
/// - <80: single-column transcript
fn chrome_visibility(width: u16, show_sidebar: bool, show_rail: bool) -> ChromeVisibility {
    ChromeVisibility {
        sidebar: show_sidebar && width >= PANES_SIDEBAR_BREAKPOINT,
        rail: show_rail && width >= PANES_RAIL_BREAKPOINT,
    }
}

/// Resolve a pane width: explicit config value (clamped) or an automatic
/// fraction of the terminal width.
fn pane_width(configured: u16, total: u16, min: u16, max: u16) -> u16 {
    let base = if configured == 0 {
        total / 5
    } else {
        configured
    };
    base.clamp(min, max)
}

/// New pane width after dragging a separator `dx` columns from `start_width`.
/// The sidebar grows when its separator moves right; the rail shrinks.
fn resize_width(start_width: u16, target: ResizeTarget, dx: i32, min: u16, max: u16) -> u16 {
    let signed = match target {
        ResizeTarget::Sidebar => dx,
        ResizeTarget::Rail => -dx,
    };
    (start_width as i32 + signed).clamp(min as i32, max as i32) as u16
}

/// Clamp a sorted pair of width bounds.
fn width_bounds(target: ResizeTarget) -> (u16, u16) {
    match target {
        ResizeTarget::Sidebar => (SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX),
        ResizeTarget::Rail => (RAIL_WIDTH_MIN, RAIL_WIDTH_MAX),
    }
}

/// Map `Alt+1..4` to a rail tab.
fn alt_rail_tab(code: KeyCode) -> Option<RailTab> {
    match code {
        KeyCode::Char('1') => Some(RailTab::Agents),
        KeyCode::Char('2') => Some(RailTab::Todos),
        KeyCode::Char('3') => Some(RailTab::Diff),
        KeyCode::Char('4') => Some(RailTab::Tools),
        _ => None,
    }
}

fn rect_contains(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
}

/// Resolve a press/release pair on a tool card into a toggle target.
///
/// A click is a press and release less than three cells apart with no drag; a
/// drag is left to selection/copy and never toggles a card.
fn resolve_click(
    pending: Option<(u16, u16, usize)>,
    up_x: u16,
    up_y: u16,
    dragged: bool,
) -> Option<usize> {
    if dragged {
        return None;
    }
    let (down_x, down_y, index) = pending?;
    (up_x.abs_diff(down_x) < 3 && up_y.abs_diff(down_y) < 3).then_some(index)
}

fn resolve_tool_click(
    pending: Option<(u16, u16, usize)>,
    up_x: u16,
    up_y: u16,
    dragged: bool,
) -> Option<usize> {
    resolve_click(pending, up_x, up_y, dragged)
}

fn resolve_turn_click(
    pending: Option<(u16, u16, usize)>,
    up_x: u16,
    up_y: u16,
    dragged: bool,
) -> Option<usize> {
    resolve_click(pending, up_x, up_y, dragged)
}

fn wrap_input_line(line: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if line.is_empty() {
        return vec![String::new()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut used = 0usize;
    for ch in line.chars() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
        if used + ch_width > width && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            used = 0;
        }
        current.push(ch);
        used += ch_width;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

fn history_matches(history: &[String], query: &str) -> Vec<String> {
    let needle = query.trim().to_ascii_lowercase();
    history
        .iter()
        .rev()
        .filter(|prompt| needle.is_empty() || prompt.to_ascii_lowercase().contains(&needle))
        .cloned()
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EditorCommand {
    program: String,
    args: Vec<String>,
}

impl EditorCommand {
    fn from_env() -> Self {
        let visual = std::env::var("VISUAL").ok();
        let editor = std::env::var("EDITOR").ok();
        Self::from_values(visual.as_deref(), editor.as_deref())
    }

    fn from_values(visual: Option<&str>, editor: Option<&str>) -> Self {
        let raw = visual
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| editor.map(str::trim).filter(|value| !value.is_empty()))
            .unwrap_or("vi");
        let mut parts = split_editor_command(raw);
        let program = parts.remove(0);
        Self {
            program,
            args: parts,
        }
    }
}

fn split_editor_command(raw: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in raw.chars() {
        if quote.is_none() && (ch == '"' || ch == '\'') {
            quote = Some(ch);
        } else if quote == Some(ch) {
            quote = None;
        } else if ch.is_whitespace() && quote.is_none() {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    if parts.is_empty() {
        parts.push("vi".to_string());
    }
    parts
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EditorOutcome {
    Cancelled,
    Replaced(String),
    Failed(String),
}

trait EditorRunner {
    fn run(&self, command: &EditorCommand, path: &std::path::Path) -> std::io::Result<bool>;
}

struct ProcessEditor;

impl EditorRunner for ProcessEditor {
    fn run(&self, command: &EditorCommand, path: &std::path::Path) -> std::io::Result<bool> {
        let status = std::process::Command::new(&command.program)
            .args(&command.args)
            .arg(path)
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .status()?;
        Ok(status.success())
    }
}

fn editor_tempfile() -> std::io::Result<std::path::PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = format!("palicode-draft-{}-{nanos}-{unique}.md", std::process::id());
    let path = std::env::temp_dir().join(name);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(path)
}

fn editor_flow(draft: &str, command: &EditorCommand, runner: &dyn EditorRunner) -> EditorOutcome {
    let path = match editor_tempfile() {
        Ok(path) => path,
        Err(err) => return EditorOutcome::Failed(err.to_string()),
    };
    let outcome = (|| -> std::io::Result<EditorOutcome> {
        std::fs::write(&path, draft)?;
        let success = runner.run(command, &path)?;
        let edited = std::fs::read_to_string(&path)?;
        if !success || edited.trim().is_empty() || edited == draft {
            Ok(EditorOutcome::Cancelled)
        } else {
            Ok(EditorOutcome::Replaced(edited))
        }
    })();
    let _ = std::fs::remove_file(&path);
    outcome.unwrap_or_else(|err| EditorOutcome::Failed(err.to_string()))
}

/// Expand `@path#L10-L20` / `@path#10-20` tokens into fenced code blocks.
///
/// Plain `@path` mentions are left untouched: the agent already resolves them.
fn expand_mention_ranges(cwd: &std::path::Path, text: &str) -> std::result::Result<String, String> {
    let regex = regex::Regex::new(r"@([^\s#]+)#(?:L)?(\d+)(?:-(?:L)?(\d*))?")
        .expect("mention range regex is valid");
    let mut output = String::new();
    let mut last = 0;
    for captures in regex.captures_iter(text) {
        let Some(whole) = captures.get(0) else {
            continue;
        };
        let path = captures
            .get(1)
            .map(|capture| capture.as_str())
            .unwrap_or("");
        let start: usize = captures[2]
            .parse()
            .map_err(|_| format!("invalid start line in {}", whole.as_str()))?;
        let end = match captures.get(3) {
            None => Some(start),
            Some(capture) if capture.as_str().is_empty() => None,
            Some(capture) => Some(
                capture
                    .as_str()
                    .parse()
                    .map_err(|_| format!("invalid end line in {}", whole.as_str()))?,
            ),
        };
        output.push_str(&text[last..whole.start()]);
        output.push_str(
            &mention_block(cwd, path, start, end)
                .map_err(|err| format!("{}: {err}", whole.as_str()))?,
        );
        last = whole.end();
    }
    output.push_str(&text[last..]);
    Ok(output)
}

fn mention_block(
    cwd: &std::path::Path,
    path: &str,
    start: usize,
    end: Option<usize>,
) -> std::result::Result<String, String> {
    if start == 0 {
        return Err("line numbers start at 1".to_string());
    }
    let full = cwd.join(path);
    let content = std::fs::read_to_string(&full)
        .map_err(|err| format!("cannot read {}: {err}", full.display()))?;
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return Err("file is empty".to_string());
    }
    let count = lines.len();
    let start = start.min(count);
    let end = end.unwrap_or(count).min(count);
    if end < start {
        return Err(format!("end line {end} is before start line {start}"));
    }
    let body = lines[start - 1..end].join("\n");
    let extension = std::path::Path::new(path)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("");
    Ok(format!("```{extension}\n{body}\n```"))
}

fn builtin_slash_commands() -> Vec<(&'static str, &'static str, bool)> {
    vec![
        (
            "agent",
            "Switch primary agent (build, plan, or custom)",
            true,
        ),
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
        (
            "provider",
            "Switch provider (opencode, opencode-go, ...)",
            true,
        ),
        ("settings", "Save an OpenCode API key", false),
        ("permissions", "Show effective permission rules", false),
        (
            "trust",
            "Trust this project so its config and rules load",
            false,
        ),
        ("theme", "Pick, preview, or set a theme", true),
        ("density", "Cycle collapsed tool output density", false),
        ("clear", "Clear conversation history", false),
        ("copy", "Copy the transcript to the clipboard", false),
        ("export", "Write the transcript to a file", true),
        ("search", "Search the transcript", true),
        ("stash", "List or restore stashed drafts", true),
        ("editor", "Edit the draft in $VISUAL/$EDITOR", false),
        ("rename", "Rename the current session", true),
        ("compact", "Compact older context", true),
        ("continue", "Ask the model to continue the last turn", false),
        ("hooks", "Show configured hooks", false),
        ("commands", "List custom commands", false),
        ("skills", "List available skills", false),
        ("agents", "List primary agents and subagents", false),
        ("processes", "Show running background processes", false),
        ("reload", "Reload commands, skills, and config", false),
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
        let mut app = app;
        // Existing pane tests exercise the classic three-column layout.
        app.config.tui.layout = crate::config::LayoutMode::Panes;
        (app, command_rx)
    }

    #[test]
    fn tasks_pane_groups_subagents_processes_and_workflows() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.overlay = Some(Overlay::Tasks {
            selected: 0,
            scroll: 0,
        });
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("Subagents"));
        assert!(text.contains("Background / monitors"));
        assert!(text.contains("Workflows"));
        assert!(text.contains("pause/resume workflow"));
    }

    #[test]
    fn workflow_run_view_lists_persisted_runs() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        let store = StateStore::open_at(&dir.path().join("state.db")).unwrap();
        store
            .save_workflow_run(&crate::state::WorkflowRunRecord {
                id: "run-1".to_string(),
                name: "release-check".to_string(),
                status: "completed".to_string(),
                agents_started: 2,
                agent_budget: 8,
                started_at: now_epoch(),
                updated_at: now_epoch(),
                report_json: "{}".to_string(),
            })
            .unwrap();
        app.store = Some(store);
        app.open_workflow_runs();
        assert!(matches!(app.overlay, Some(Overlay::WorkflowRuns { .. })));
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| {
                if let Some(overlay) = app.overlay.take() {
                    if let Overlay::WorkflowRuns {
                        runs,
                        selected,
                        scroll,
                    } = &overlay
                    {
                        app.render_workflow_runs(frame, runs, *selected, *scroll);
                    }
                    app.overlay = Some(overlay);
                }
            })
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("release-check"));
        assert!(text.contains("completed"));
        assert!(text.contains("agents 2/8"));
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
            chrome_visibility(99, true, true),
            ChromeVisibility {
                sidebar: false,
                rail: false
            }
        );
        assert_eq!(
            chrome_visibility(100, true, true),
            ChromeVisibility {
                sidebar: true,
                rail: false
            }
        );
        assert_eq!(
            chrome_visibility(119, true, true),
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
    fn panes_breakpoints_at_sixty_eighty_hundred_twenty_140() {
        // <80: single column.
        assert_eq!(
            chrome_visibility(60, true, true),
            ChromeVisibility {
                sidebar: false,
                rail: false
            }
        );
        // 80-99: chat only; both side panes are overlays.
        assert_eq!(
            chrome_visibility(80, true, true),
            ChromeVisibility {
                sidebar: false,
                rail: false
            }
        );
        // 100-119: sidebar + chat; rail is an overlay.
        assert_eq!(
            chrome_visibility(100, true, true),
            ChromeVisibility {
                sidebar: true,
                rail: false
            }
        );
        // >=120: three columns.
        for width in [120, 140] {
            assert_eq!(
                chrome_visibility(width, true, true),
                ChromeVisibility {
                    sidebar: true,
                    rail: true
                }
            );
        }
        // The toggles still gate visibility independently.
        assert_eq!(
            chrome_visibility(140, false, true),
            ChromeVisibility {
                sidebar: false,
                rail: true
            }
        );
        assert_eq!(
            chrome_visibility(140, true, false),
            ChromeVisibility {
                sidebar: true,
                rail: false
            }
        );
    }

    #[test]
    fn panes_use_overlays_for_hidden_chrome() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());

        // 100 cols: the sidebar still fits inline; the rail is overlay-only.
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(app.show_sidebar);
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert!(
            !app.show_sidebar,
            "Ctrl+B toggles the inline sidebar at 100"
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert!(matches!(app.overlay, Some(Overlay::Rail(_))));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.overlay.is_none());

        // 80 cols: neither side pane fits inline, so both open as overlays.
        terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert!(matches!(app.overlay, Some(Overlay::Sessions(_))));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.overlay.is_none());
        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert!(matches!(app.overlay, Some(Overlay::Rail(_))));
    }

    #[test]
    fn rail_tab_config_mapping_and_wraparound() {
        assert_eq!(RailTab::from_config("agents"), RailTab::Agents);
        assert_eq!(RailTab::from_config(" Todos "), RailTab::Todos);
        assert_eq!(RailTab::from_config("DIFF"), RailTab::Diff);
        assert_eq!(RailTab::from_config("tools"), RailTab::Tools);
        assert_eq!(RailTab::from_config("nonsense"), RailTab::Agents);
        assert_eq!(RailTab::Agents.prev(), RailTab::Tools);
        assert_eq!(RailTab::Tools.next(), RailTab::Agents);
        assert_eq!(RailTab::ALL.len(), 4);
    }

    #[test]
    fn panes_render_across_breakpoints_without_panicking() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.chat.push_user("hello");
        app.chat.append_delta("a reply");
        app.chat.end_streaming();
        for (width, height) in [
            (50, 14),
            (60, 18),
            (80, 24),
            (100, 30),
            (120, 32),
            (140, 40),
            (200, 50),
        ] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| app.draw(frame)).unwrap();
            assert!(app.layout.chat.width > 0, "no chat at {width}x{height}");
        }
    }

    #[test]
    fn pane_width_clamps_explicit_and_auto_values() {
        // Auto is a fifth of the terminal, clamped to the pane range.
        assert_eq!(pane_width(0, 60, SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX), 22);
        assert_eq!(pane_width(0, 200, SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX), 40);
        assert_eq!(pane_width(0, 60, RAIL_WIDTH_MIN, RAIL_WIDTH_MAX), 28);
        assert_eq!(pane_width(0, 200, RAIL_WIDTH_MIN, RAIL_WIDTH_MAX), 40);
        // Explicit values clamp to the configured range.
        assert_eq!(
            pane_width(10, 200, SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX),
            22
        );
        assert_eq!(
            pane_width(99, 200, SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX),
            40
        );
        assert_eq!(
            pane_width(30, 200, SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX),
            30
        );
        assert_eq!(pane_width(10, 200, RAIL_WIDTH_MIN, RAIL_WIDTH_MAX), 28);
        assert_eq!(pane_width(99, 200, RAIL_WIDTH_MIN, RAIL_WIDTH_MAX), 48);
    }

    #[test]
    fn resize_width_clamps_and_respects_separator_side() {
        // Sidebar grows when its separator moves right.
        assert_eq!(resize_width(30, ResizeTarget::Sidebar, 5, 22, 40), 35);
        assert_eq!(resize_width(30, ResizeTarget::Sidebar, -20, 22, 40), 22);
        assert_eq!(resize_width(30, ResizeTarget::Sidebar, 40, 22, 40), 40);
        // Rail shrinks when its separator moves right.
        assert_eq!(resize_width(40, ResizeTarget::Rail, 5, 28, 48), 35);
        assert_eq!(resize_width(40, ResizeTarget::Rail, -20, 28, 48), 48);
        assert_eq!(resize_width(40, ResizeTarget::Rail, 40, 28, 48), 28);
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

    fn screen_text(terminal: &Terminal<TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn focus_layout_renders_header_footer_and_composer() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        app.chat.push_user("hello focus");
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("palicode"), "{text}");
        assert!(text.contains("hello focus"), "{text}");
        assert!(text.contains("›"), "{text}");
        assert!(text.contains("BUILD"), "{text}");
        assert!(text.contains("insert"), "{text}");
        assert!(!text.contains("BUILD · insert"), "{text}");
        assert_eq!(app.layout.sessions, Rect::default());
        assert!(app.layout.input.width > 0);
    }

    #[test]
    fn focus_transcript_with_math_and_tools_snapshot() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        app.chat.push_user("add latex support");
        app.chat.append_delta(
            "Here is the fraction and a code block:\n\n$$\\frac{a+b}{c^2} = \\sqrt{d}$$\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n",
        );
        app.chat.end_streaming();
        let mut tool =
            crate::ui::chat::ToolLogEntry::new("t1", "run_shell", r#"{"command":"cargo test"}"#);
        tool.tail = "running 12 tests\n".to_string();
        app.tools.push(tool);
        app.chat.push_tool(0);
        let mut terminal = Terminal::new(TestBackend::new(100, 36)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains('─'), "{text}");
        assert!(text.contains("Bash(cargo test)"), "{text}");
        assert!(text.contains("1 │"), "{text}");
    }

    #[test]
    fn focus_shortcuts_open_session_and_rail_overlays() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert!(matches!(app.overlay, Some(Overlay::Sessions(_))));
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.overlay.is_none());
        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert!(matches!(app.overlay, Some(Overlay::Rail(_))));
        terminal.draw(|frame| app.draw(frame)).unwrap();
    }

    #[test]
    fn escaping_focus_diff_restores_chat_focus() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        app.main_view = MainView::Diff;
        app.focus = Focus::Diff;
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.main_view, MainView::Chat);
        assert_eq!(app.focus, Focus::Chat);

        // The composer accepts typing again.
        app.chat_insert = true;
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert_eq!(app.input.value(), "x");
    }

    #[test]
    fn focus_diff_help_and_quit_stay_reachable() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        app.main_view = MainView::Diff;
        app.focus = Focus::Diff;
        app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
        assert!(matches!(app.overlay, Some(Overlay::Help { .. })));

        app.overlay = None;
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert!(app.should_quit);
    }

    #[test]
    fn focus_layout_survives_small_terminals() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        for (width, height) in [(50, 14), (60, 16), (80, 24)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| app.draw(frame)).unwrap();
        }
    }

    #[test]
    fn busy_submit_queues_and_turn_finish_dispatches_once() {
        let dir = tempdir().unwrap();
        let (mut app, mut rx) = test_app(dir.path());
        app.busy = true;
        app.input.set("next step");
        app.submit_input();
        assert_eq!(app.queue.len(), 1);
        assert!(app.input.is_empty());
        app.on_ui_message(crate::ui::worker::UiMessage::TurnFinished);
        assert!(app.queue.is_empty());
        let mut submitted = None;
        while let Ok(command) = rx.try_recv() {
            if let AgentCommand::Submit(prompt) = command {
                submitted = Some(prompt);
            }
        }
        assert_eq!(submitted.as_deref(), Some("next step"));
    }

    #[test]
    fn ctrl_x_cancels_the_last_queued_prompt() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.busy = true;
        app.input.set("one");
        app.submit_input();
        app.input.set("two");
        app.submit_input();
        assert_eq!(app.queue.len(), 2);
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert_eq!(app.queue.len(), 1);
        assert_eq!(app.queue.front().unwrap().text, "one");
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
        assert!(app.layout.chat.height > 0);
    }

    #[test]
    fn pane_widths_use_config_and_drag_resizes_in_memory() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.sidebar_width = 26;
        app.rail_width = 34;
        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert_eq!(app.layout.sessions.width, 26);
        let rail_sep = app.rail_separator.expect("rail separator recorded");

        // Drag the rail separator left to widen the rail by 4 columns.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rail_sep.x,
            row: rail_sep.y + 2,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: rail_sep.x.saturating_sub(4),
            row: rail_sep.y + 2,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: rail_sep.x.saturating_sub(4),
            row: rail_sep.y + 2,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.rail_width, 38);
        assert!(
            app.selection.is_none(),
            "separator drag must not select text"
        );
    }

    #[test]
    fn dragging_a_separator_clamps_to_the_pane_bounds() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.sidebar_width = 26;
        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let sep = app.sidebar_separator.expect("sidebar separator recorded");

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: sep.x,
            row: sep.y + 2,
            modifiers: KeyModifiers::NONE,
        });
        // Drag far right; the sidebar clamps at its maximum.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: sep.x + 200,
            row: sep.y + 2,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.sidebar_width, SIDEBAR_WIDTH_MAX);
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: sep.x + 200,
            row: sep.y + 2,
            modifiers: KeyModifiers::NONE,
        });
    }

    #[test]
    fn double_clicking_a_separator_resets_it_to_auto() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.sidebar_width = 30;
        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let sep = app.sidebar_separator.expect("sidebar separator recorded");
        for _ in 0..2 {
            app.handle_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: sep.x,
                row: sep.y + 2,
                modifiers: KeyModifiers::NONE,
            });
            app.handle_mouse(MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: sep.x,
                row: sep.y + 2,
                modifiers: KeyModifiers::NONE,
            });
        }
        assert_eq!(app.sidebar_width, 0);
    }

    #[test]
    fn rail_tab_selection_survives_resize_and_changes_the_inline_body() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.rail_tab = RailTab::Diff;
        app.chat.push_user("hello");
        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert_eq!(app.rail_tab, RailTab::Diff);
        let text = screen_text(&terminal);
        assert!(text.contains("alt+1..4"), "{text}");

        // A narrower terminal hides the inline rail but keeps the selection.
        terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert_eq!(app.rail_tab, RailTab::Diff);
        assert_eq!(app.layout.agents, Rect::default());
    }

    #[test]
    fn overlay_renders_each_rail_tab() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        for tab in RailTab::ALL {
            app.open_rail(tab);
            let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
            terminal.draw(|frame| app.draw(frame)).unwrap();
            assert!(matches!(
                app.overlay,
                Some(Overlay::Rail(RailState { tab: current })) if current == tab
            ));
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
    fn ctrl_c_interrupts_then_quits_on_second_press() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.busy = true;
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!app.should_quit);
        assert!(
            app.interrupt.load(std::sync::atomic::Ordering::SeqCst),
            "first Ctrl+C should interrupt the turn"
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.should_quit);
    }

    #[test]
    fn esc_in_normal_mode_keeps_the_draft() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.chat_insert = false;
        app.input.set("keep me");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.chat_insert);
        assert_eq!(app.input.value(), "keep me");
    }

    #[test]
    fn q_while_busy_requires_confirmation() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.chat_insert = false;
        app.busy = true;
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert!(!app.should_quit);
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert!(app.should_quit);
    }

    #[test]
    fn shift_enter_inserts_a_newline() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.input.set("first");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        app.input.insert('s');
        assert_eq!(app.input.value(), "first\ns");
    }

    #[test]
    fn overlay_wheel_moves_the_selection() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.tools.push(crate::ui::chat::ToolLogEntry::new(
            "1",
            "read_file",
            r#"{"path":"a.rs"}"#,
        ));
        app.tools.push(crate::ui::chat::ToolLogEntry::new(
            "2",
            "read_file",
            r#"{"path":"b.rs"}"#,
        ));
        app.overlay = Some(Overlay::Tools(ToolsOverlay { selected: 0 }));
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        match &app.overlay {
            Some(Overlay::Tools(state)) => assert_eq!(state.selected, 1),
            _ => panic!("expected tools overlay"),
        }
    }

    #[test]
    fn ascii_glyphs_replace_unicode_chrome() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.theme = app.theme.with_glyphs(crate::ui::theme::Glyphs::ascii());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        app.chat.push_user("hello");
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains('>'), "{text}");
        assert!(!text.contains('›'), "{text}");
    }

    #[test]
    fn rendered_focus_layout_has_no_emoji() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        app.chat.push_user("hello");
        app.chat.append_delta("a reply");
        app.chat.end_streaming();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text = screen_text(&terminal);
        for ch in text.chars() {
            assert!(
                !matches!(ch as u32, 0x1F000..=0x1FAFF),
                "emoji in rendered UI: {ch:?}"
            );
        }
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
    fn clicking_a_tool_card_toggles_it() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        app.chat.push_user("question");
        let mut tool = crate::ui::chat::ToolLogEntry::new("t1", "run_shell", r#"{"command":"ls"}"#);
        tool.finish("alpha\nbeta\ngamma".to_string(), false, Some(1), Some(0));
        app.tools.push(tool);
        app.chat.push_tool(0);
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();

        let hit = app.chat.tool_hitboxes()[0];
        let row = app.transcript_area.y + (hit.start - app.chat.scroll as usize) as u16;
        let column = app.transcript_area.x + 1;
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.handle_mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            });
        }
        assert!(app.tools[0].expanded);

        terminal.draw(|frame| app.draw(frame)).unwrap();
        let hit = app.chat.tool_hitboxes()[0];
        let row = app.transcript_area.y + (hit.start - app.chat.scroll as usize) as u16;
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.handle_mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            });
        }
        assert!(!app.tools[0].expanded);
    }

    #[test]
    fn tool_click_is_not_a_drag() {
        assert_eq!(resolve_tool_click(Some((10, 5, 2)), 10, 5, false), Some(2));
        assert_eq!(resolve_tool_click(Some((10, 5, 2)), 12, 5, false), Some(2));
        assert_eq!(resolve_tool_click(Some((10, 5, 2)), 13, 5, false), None);
        assert_eq!(resolve_tool_click(Some((10, 5, 2)), 10, 5, true), None);
        assert_eq!(resolve_tool_click(None, 10, 5, false), None);
    }

    #[test]
    fn density_command_cycles_tool_density() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.tool_density = crate::config::ToolDensity::Normal;
        app.chat.tool_density = crate::config::ToolDensity::Normal;
        app.input.set("/density");
        app.submit_input();
        assert_eq!(
            app.config.tui.tool_density,
            crate::config::ToolDensity::Verbose
        );
        assert_eq!(app.chat.tool_density, crate::config::ToolDensity::Verbose);
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.text.contains("verbose")),
            "expected a density notification"
        );
    }

    #[test]
    fn busy_footer_shows_elapsed_and_idle_ticks_stay_clean() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        app.chat.push_user("question");
        app.busy = true;
        app.status_text = "streaming".to_string();
        app.turn_started = Some(Instant::now());
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("streaming · 0s"), "{text}");

        // Idle ticks must not schedule redraws.
        app.dirty = false;
        app.busy = false;
        app.toast = None;
        app.on_tick();
        assert!(!app.dirty, "idle tick should not repaint");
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
    fn ctrl_r_opens_incremental_history_search() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.record_prompt("first prompt");
        app.record_prompt("second prompt");
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        let Some(Overlay::History(state)) = &app.overlay else {
            panic!("expected the history overlay");
        };
        assert_eq!(state.matches, vec!["second prompt", "first prompt"]);

        // Typing filters incrementally, newest first.
        for ch in "first".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let Some(Overlay::History(state)) = &app.overlay else {
            panic!("expected the history overlay");
        };
        assert_eq!(state.matches, vec!["first prompt"]);

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.overlay.is_none());
        assert_eq!(app.input.value(), "first prompt");
    }

    #[test]
    fn ctrl_r_falls_back_to_cycling_when_history_is_empty() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert!(app.overlay.is_none());
        assert!(app.input.is_empty());
    }

    #[test]
    fn ctrl_s_stashes_and_cycles_drafts() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        for index in 0..7 {
            app.input.set(format!("draft {index}"));
            app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
            assert!(app.input.is_empty());
        }
        assert_eq!(app.stash.len(), 5);
        assert_eq!(app.stash.front().map(String::as_str), Some("draft 6"));
        assert_eq!(app.stash.back().map(String::as_str), Some("draft 2"));

        // Empty composer restores most recent, repeated presses walk older
        // entries without losing them.
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(app.input.value(), "draft 6");
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(app.input.value(), "draft 5");
        assert_eq!(app.stash.len(), 5);

        // Typing something new stashes instead of cycling.
        app.input.set("fresh");
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert!(app.input.is_empty());
        assert_eq!(app.stash.front().map(String::as_str), Some("fresh"));
        assert_eq!(app.stash.len(), 5);
    }

    #[test]
    fn slash_stash_lists_and_restores_indexes() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.stash.push_front("old".to_string());
        app.stash.push_front("new".to_string());
        app.input.set("/stash");
        app.submit_input();
        assert!(
            app.chat.items.iter().any(
                |item| matches!(item, ChatItem::Info(text) if text.contains("1. new") && text.contains("2. old"))
            )
        );
        app.input.set("/stash 2");
        app.submit_input();
        assert_eq!(app.input.value(), "old");
    }

    #[test]
    fn ctrl_enter_steers_only_when_busy_empty_and_queued() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.busy = true;
        app.input.set("one");
        app.submit_input();
        app.input.set("two");
        app.submit_input();
        assert_eq!(app.queue.len(), 2);
        assert!(app.input.is_empty());

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        assert!(app.interrupt.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(app.queue.len(), 2);
        assert!(app.input.is_empty());

        // While editing, Ctrl+Enter stays a newline.
        app.interrupt
            .store(false, std::sync::atomic::Ordering::SeqCst);
        app.input.set("typing");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        assert_eq!(app.input.value(), "typing\n");
        assert!(!app.interrupt.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn steer_dispatches_the_queue_head_after_the_turn_stops() {
        let dir = tempdir().unwrap();
        let (mut app, mut rx) = test_app(dir.path());
        app.busy = true;
        app.input.set("one");
        app.submit_input();
        app.input.set("two");
        app.submit_input();
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        app.on_ui_message(crate::ui::worker::UiMessage::TurnFinished);
        let mut submitted = Vec::new();
        while let Ok(command) = rx.try_recv() {
            if let AgentCommand::Submit(prompt) = command {
                submitted.push(prompt);
            }
        }
        assert_eq!(submitted, vec!["one".to_string()]);
        assert_eq!(app.queue.len(), 1);
        assert_eq!(
            app.queue.front().map(|prompt| prompt.text.as_str()),
            Some("two")
        );
    }

    #[test]
    fn editor_command_prefers_visual_then_editor() {
        assert_eq!(
            EditorCommand::from_values(Some("code --wait"), Some("nano")),
            EditorCommand {
                program: "code".to_string(),
                args: vec!["--wait".to_string()],
            }
        );
        assert_eq!(
            EditorCommand::from_values(Some("  "), Some("vim -u NONE")),
            EditorCommand {
                program: "vim".to_string(),
                args: vec!["-u".to_string(), "NONE".to_string()],
            }
        );
        assert_eq!(
            EditorCommand::from_values(None, None),
            EditorCommand {
                program: "vi".to_string(),
                args: Vec::new(),
            }
        );
    }

    struct MockEditor {
        replacement: Option<String>,
        success: bool,
    }

    impl EditorRunner for MockEditor {
        fn run(&self, _command: &EditorCommand, path: &std::path::Path) -> std::io::Result<bool> {
            if let Some(replacement) = &self.replacement {
                std::fs::write(path, replacement)?;
            }
            Ok(self.success)
        }
    }

    #[test]
    fn editor_cancel_keeps_the_draft_and_changes_replace_it() {
        let command = EditorCommand::from_values(Some("vim"), None);
        let cancel = editor_flow(
            "original",
            &command,
            &MockEditor {
                replacement: None,
                success: true,
            },
        );
        assert_eq!(cancel, EditorOutcome::Cancelled);

        let empty = editor_flow(
            "original",
            &command,
            &MockEditor {
                replacement: Some("   ".to_string()),
                success: true,
            },
        );
        assert_eq!(empty, EditorOutcome::Cancelled);

        let failed = editor_flow(
            "original",
            &command,
            &MockEditor {
                replacement: Some("changed".to_string()),
                success: false,
            },
        );
        assert_eq!(failed, EditorOutcome::Cancelled);

        let replaced = editor_flow(
            "original",
            &command,
            &MockEditor {
                replacement: Some("changed".to_string()),
                success: true,
            },
        );
        assert_eq!(replaced, EditorOutcome::Replaced("changed".to_string()));
    }

    #[test]
    fn mention_ranges_expand_to_fenced_blocks() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join("demo.rs"),
            "line one\nline two\nline three\nline four\n",
        )
        .unwrap();
        let cwd = dir.path();

        let expanded = expand_mention_ranges(cwd, "look @demo.rs#L2-L3 please").unwrap();
        assert_eq!(expanded, "look ```rs\nline two\nline three\n``` please");

        let expanded = expand_mention_ranges(cwd, "@demo.rs#2-3").unwrap();
        assert_eq!(expanded, "```rs\nline two\nline three\n```");

        // Ranges clamp to the file length.
        let expanded = expand_mention_ranges(cwd, "@demo.rs#L3-L99").unwrap();
        assert_eq!(expanded, "```rs\nline three\nline four\n```");

        // Open-ended single line and to-EOF forms.
        assert_eq!(
            expand_mention_ranges(cwd, "@demo.rs#L2").unwrap(),
            "```rs\nline two\n```"
        );
        assert_eq!(
            expand_mention_ranges(cwd, "@demo.rs#L3-").unwrap(),
            "```rs\nline three\nline four\n```"
        );

        // Plain mentions are untouched.
        assert_eq!(expand_mention_ranges(cwd, "@demo.rs").unwrap(), "@demo.rs");
    }

    #[test]
    fn mention_ranges_reject_invalid_files_and_lines() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("demo.rs"), "one\ntwo\nthree\nfour\n").unwrap();
        let cwd = dir.path();
        assert!(expand_mention_ranges(cwd, "@missing.rs#L1-L2").is_err());
        assert!(expand_mention_ranges(cwd, "@demo.rs#L0-L1").is_err());
        assert!(expand_mention_ranges(cwd, "@demo.rs#L3-L2").is_err());
    }

    #[test]
    fn invalid_mention_range_keeps_composer_and_does_not_send() {
        let dir = tempdir().unwrap();
        let (mut app, mut rx) = test_app(dir.path());
        app.input.set("@missing.rs#L1-L2 please");
        app.submit_input();
        assert_eq!(app.input.value(), "@missing.rs#L1-L2 please");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn multiline_composer_shows_a_dim_marker() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        app.chat.push_user("hello");
        app.input.set("first\nsecond");
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("[multiline]"));
    }

    #[test]
    fn session_ui_persists_across_switches_when_store_available() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        let store = StateStore::open_at(&dir.path().join("state.db")).unwrap();
        app.store = Some(store);
        app.session_meta.push(SessionMeta {
            id: "other".to_string(),
            title: "Other".to_string(),
            turns: 0,
            updated: now_epoch(),
            status: SESSION_ACTIVE.to_string(),
        });
        app.store
            .as_ref()
            .unwrap()
            .save_session_ui(
                "other",
                &SessionUiRecord {
                    draft: "persisted draft".to_string(),
                    queue: vec![QueuedPromptRecord {
                        text: "persisted queue".to_string(),
                        queued_at: 7,
                    }],
                    stash: vec!["persisted stash".to_string()],
                },
            )
            .unwrap();
        app.switch_session("other".to_string());
        assert_eq!(app.input.value(), "persisted draft");
        assert_eq!(app.queue.len(), 1);
        assert_eq!(
            app.queue.front().map(|prompt| prompt.text.as_str()),
            Some("persisted queue")
        );
        assert_eq!(
            app.stash.front().map(String::as_str),
            Some("persisted stash")
        );
    }

    #[test]
    fn session_ui_switch_falls_back_to_memory_without_a_store() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        let first = app.current_session.clone();
        app.input.set("unsaved draft");
        app.stash.push_front("unsaved stash".to_string());
        app.new_session();
        assert!(app.input.is_empty());
        app.switch_session(first);
        assert_eq!(app.input.value(), "unsaved draft");
        assert_eq!(app.stash.front().map(String::as_str), Some("unsaved stash"));
    }

    #[test]
    fn hydrate_restores_persisted_composer_state() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        let store = StateStore::open_at(&dir.path().join("state.db")).unwrap();
        store
            .save_session_ui(
                &app.current_session,
                &SessionUiRecord {
                    draft: "hydrated draft".to_string(),
                    queue: vec![QueuedPromptRecord {
                        text: "hydrated queue".to_string(),
                        queued_at: 3,
                    }],
                    stash: vec!["hydrated stash".to_string()],
                },
            )
            .unwrap();
        app.store = Some(store);
        app.on_ui_message(UiMessage::Hydrated {
            messages: Vec::new(),
            recovered: None,
        });
        assert_eq!(app.input.value(), "hydrated draft");
        assert_eq!(app.queue.len(), 1);
        assert_eq!(
            app.stash.front().map(String::as_str),
            Some("hydrated stash")
        );
    }

    #[test]
    fn hydration_replaces_the_transcript_and_reenables_input() {
        let dir = tempdir().unwrap();
        let (mut app, mut rx) = test_app(dir.path());
        app.set_pending_hydration(true);
        app.input.set("too soon");
        app.submit_input();
        assert!(rx.try_recv().is_err(), "input must wait for hydration");

        app.on_ui_message(UiMessage::Hydrated {
            messages: vec![
                Message::user("hello"),
                Message::assistant(Some("hi".to_string()), Vec::new()),
            ],
            recovered: None,
        });
        assert!(!app.pending_hydration);
        assert!(
            app.chat
                .items
                .iter()
                .any(|item| matches!(item, ChatItem::User(text) if text == "hello"))
        );

        app.input.set("now");
        app.submit_input();
        assert!(matches!(rx.try_recv(), Ok(AgentCommand::Submit(prompt)) if prompt == "now"));
    }

    #[test]
    fn models_loaded_warms_the_picker_without_a_round_trip() {
        let dir = tempdir().unwrap();
        let (mut app, mut rx) = test_app(dir.path());
        app.on_ui_message(UiMessage::ModelsLoaded {
            provider: "ollama".to_string(),
            model: "qwen3.5:9b".to_string(),
            groups: vec![ModelGroup {
                provider: "ollama".to_string(),
                models: vec!["qwen3.5:9b".to_string()],
                error: None,
                has_credentials: true,
            }],
        });
        assert!(!app.connecting);
        app.open_models();
        assert!(matches!(
            app.overlay,
            Some(Overlay::Models(ref picker)) if !picker.loading && picker.entries.len() == 1
        ));
        assert!(rx.try_recv().is_err(), "cached models must not probe again");
    }

    #[test]
    fn detects_a_verify_command_from_the_stack() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        assert_eq!(detected_verify(dir.path()), Some("cargo test"));
        let empty = tempdir().unwrap();
        assert_eq!(detected_verify(empty.path()), None);
    }

    #[test]
    fn tab_toggles_plan_and_build_in_normal_mode() {
        let dir = tempdir().unwrap();
        let (mut app, mut rx) = test_app(dir.path());
        app.chat_insert = false;
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(rx.try_recv(), Ok(AgentCommand::SetAgent(name)) if name == "plan"));
        // The worker reports the change asynchronously; simulate it.
        app.ui_mode = UiMode::Plan;
        app.active_agent = "plan".to_string();
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE));
        assert!(matches!(rx.try_recv(), Ok(AgentCommand::SetAgent(name)) if name == "build"));
        assert!(matches!(rx.try_recv(), Ok(AgentCommand::SetMode(_))));
    }

    #[test]
    fn tab_never_switches_modes_while_typing() {
        let dir = tempdir().unwrap();
        let (mut app, mut rx) = test_app(dir.path());
        assert!(app.chat_insert);
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(
            rx.try_recv().is_err(),
            "Tab must not switch modes in insert mode"
        );
        assert_eq!(app.input.value(), "  ");
    }

    #[test]
    fn ctrl_tab_cycles_panes() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL));
        assert_eq!(app.focus, Focus::Diff);
    }

    #[test]
    fn ctrl_g_cycles_to_the_next_primary_agent() {
        let dir = tempdir().unwrap();
        let (mut app, mut rx) = test_app(dir.path());
        app.chat_insert = false;
        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(matches!(rx.try_recv(), Ok(AgentCommand::SetAgent(name)) if name == "plan"));
    }

    #[test]
    fn header_and_chat_title_show_the_active_agent_name() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.active_agent = "reviewer".to_string();
        app.chat.push_user("hello reviewer");
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();

        app.config.tui.layout = crate::config::LayoutMode::Focus;
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("REVIEWER"), "{text}");
        assert!(!text.contains("BUILD"), "{text}");

        app.config.tui.layout = crate::config::LayoutMode::Panes;
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("Chat · REVIEWER · INSERT"), "{text}");
    }

    #[test]
    fn agent_label_falls_back_to_ui_mode_when_active_agent_is_empty() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.active_agent = String::new();
        app.ui_mode = UiMode::Plan;
        assert_eq!(app.agent_label(), "PLAN");
        app.ui_mode = UiMode::Build;
        assert_eq!(app.agent_label(), "BUILD");
    }

    #[test]
    fn agent_command_lists_and_switches() {
        let dir = tempdir().unwrap();
        let (mut app, mut rx) = test_app(dir.path());
        app.input.set("/agent next");
        app.submit_input();
        assert!(matches!(rx.try_recv(), Ok(AgentCommand::SetAgent(name)) if name == "plan"));
        app.input.set("/agent");
        app.submit_input();
        let text = format!("{:?}", app.chat.items);
        assert!(text.contains("agents") || text.contains("Agents"));
    }

    #[test]
    fn f12_toggles_the_performance_hud() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        app.handle_key(KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE));
        assert!(app.hud);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        app.handle_key(KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE));
        assert!(!app.hud);
    }

    #[test]
    fn multiline_input_and_mention_index_are_available() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("src.rs"), "fn main() {}").unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.mention_files = crate::context::mention::load_or_build(dir.path());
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
    fn typing_slash_opens_filtered_command_picker() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        assert!(matches!(app.overlay, Some(Overlay::Commands(_))));
        for ch in "ag".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let Some(Overlay::Commands(state)) = &app.overlay else {
            panic!("expected command picker");
        };
        assert!(
            state
                .entries
                .iter()
                .any(|entry| entry.insert.starts_with("/agent"))
        );
        assert!(
            state
                .entries
                .iter()
                .all(|entry| entry.insert.contains("ag"))
        );
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        assert!(app.input.value().starts_with("/agent "));
    }

    #[test]
    fn palette_slash_query_lists_and_runs_builtin_commands() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.open_palette();
        for ch in "/help".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let actions = app.filtered_actions("/help");
        assert!(
            actions.iter().any(|action| action.label() == "/help"),
            "slash commands should be searchable in the palette: {actions:?}"
        );
        assert!(
            app.filtered_actions("rename")
                .iter()
                .any(|action| action.label() == "/rename"),
            "commands with no matching app action should still appear"
        );
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.overlay, Some(Overlay::Help { .. })));
    }

    #[test]
    fn palette_keeps_insert_mode_for_slash_command_arguments() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.open_palette();
        for ch in "/rename".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.overlay.is_none());
        assert_eq!(app.input.value(), "/rename ");
        assert!(app.chat_insert);
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert_eq!(app.input.value(), "/rename x");
    }

    #[test]
    fn palette_custom_command_keeps_insert_mode_after_selection() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".palicode/commands")).unwrap();
        std::fs::write(
            dir.path().join(".palicode/commands/deploy.md"),
            "---\ndescription: Deploy\n---\nDeploy $ARGUMENTS",
        )
        .unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.open_palette();
        for ch in "deploy".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.input.value(), "/deploy ");
        assert!(app.chat_insert);
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        assert_eq!(app.input.value(), "/deploy s");
    }

    #[test]
    fn input_height_grows_for_wrapped_prompt_text() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        let short = app.composer_height(40, true);
        app.input.set("x".repeat(200));
        let long = app.composer_height(40, true);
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

    fn push_test_diff(app: &mut App) {
        app.on_agent_event(AgentEvent::Diff {
            tool: "edit_file".to_string(),
            diff: "--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+TWO\n".to_string(),
        });
    }

    #[test]
    fn diff_focus_owns_n_and_never_starts_a_new_session() {
        for layout in [
            crate::config::LayoutMode::Panes,
            crate::config::LayoutMode::Focus,
        ] {
            let dir = tempdir().unwrap();
            let (mut app, _rx) = test_app(dir.path());
            app.config.tui.layout = layout;
            let session = app.current_session.clone();
            let sessions = app.session_meta.len();
            push_test_diff(&mut app);
            assert_eq!(app.focus, Focus::Diff);
            app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
            assert_eq!(app.current_session, session);
            assert_eq!(app.session_meta.len(), sessions);
        }
    }

    #[test]
    fn plan_build_toggle_works_from_diff_view_in_focus_layout() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        push_test_diff(&mut app);
        assert_eq!(app.main_view, MainView::Diff);
        let start = app.ui_mode;
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_ne!(app.ui_mode, start);
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE));
        assert_eq!(app.ui_mode, start);
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_ne!(app.ui_mode, start);
    }

    #[test]
    fn help_overlay_scrolls_with_keys_and_respects_vim_nav() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert!(matches!(app.overlay, Some(Overlay::Help { scroll: 1 })));
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert!(matches!(app.overlay, Some(Overlay::Help { scroll: 2 })));
        app.config.tui.vim_nav = false;
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert!(matches!(app.overlay, Some(Overlay::Help { scroll: 2 })));
        app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        assert!(matches!(app.overlay, Some(Overlay::Help { scroll: 12 })));
    }

    #[test]
    fn vim_nav_moves_list_selection_until_a_filter_is_typed() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.session_meta.push(SessionMeta {
            id: "other".to_string(),
            title: "Other".to_string(),
            turns: 0,
            updated: now_epoch(),
            status: SESSION_ACTIVE.to_string(),
        });
        app.open_session_list();
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert!(matches!(app.overlay, Some(Overlay::Sessions(_))));
        if let Some(Overlay::Sessions(state)) = &app.overlay {
            assert_eq!(state.selected, 1);
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        if let Some(Overlay::Sessions(state)) = &app.overlay {
            assert_eq!(state.filter.value(), "xj");
        } else {
            panic!("sessions overlay closed");
        }

        app.overlay = None;
        app.open_palette();
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        if let Some(Overlay::Palette(state)) = &app.overlay {
            assert_eq!(state.selected, 1);
        } else {
            panic!("palette overlay closed");
        }
        app.config.tui.vim_nav = false;
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        if let Some(Overlay::Palette(state)) = &app.overlay {
            assert_eq!(state.input.value(), "j");
        } else {
            panic!("palette overlay closed");
        }
    }

    #[test]
    fn tool_overlay_jk_requires_vim_nav() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.tools
            .push(crate::ui::chat::ToolLogEntry::new("t1", "run_shell", "{}"));
        app.tools
            .push(crate::ui::chat::ToolLogEntry::new("t2", "run_shell", "{}"));
        app.open_tools();
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        if let Some(Overlay::Tools(state)) = &app.overlay {
            assert_eq!(state.selected, 0);
        }
        app.config.tui.vim_nav = false;
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        if let Some(Overlay::Tools(state)) = &app.overlay {
            assert_eq!(state.selected, 0);
        }
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        if let Some(Overlay::Tools(state)) = &app.overlay {
            assert_eq!(state.selected, 1);
        }
    }

    #[test]
    fn global_chords_do_not_mutate_state_under_an_overlay() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.busy = true;
        app.input.set("queued");
        app.submit_input();
        assert_eq!(app.queue.len(), 1);
        app.tools
            .push(crate::ui::chat::ToolLogEntry::new("t1", "run_shell", "{}"));
        assert!(!app.tools[0].expanded);
        app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert_eq!(app.queue.len(), 1);
        assert!(!app.tools[0].expanded);
        assert!(app.show_sidebar);
        assert!(app.show_rail);
        assert!(matches!(app.overlay, Some(Overlay::Help { scroll: 0 })));

        // Ctrl+K is the exception: it replaces the overlay with the palette,
        // and still toggles itself closed.
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert!(matches!(app.overlay, Some(Overlay::Palette(_))));
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert!(app.overlay.is_none());

        // Chords must not leak into filter inputs, but Ctrl+K replaces the
        // command picker instead of typing a stray 'k'.
        app.input.set("/");
        app.open_commands();
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert!(matches!(
            &app.overlay,
            Some(Overlay::Palette(state)) if state.input.is_empty()
        ));
    }

    #[test]
    fn palette_and_settings_chords_close_their_own_overlays() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());

        app.open_palette();
        assert!(matches!(app.overlay, Some(Overlay::Palette(_))));
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert!(app.overlay.is_none());
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert!(matches!(app.overlay, Some(Overlay::Palette(_))));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.overlay.is_none());

        app.open_settings();
        assert!(matches!(app.overlay, Some(Overlay::Settings(_))));
        app.handle_key(KeyEvent::new(KeyCode::Char(','), KeyModifiers::CONTROL));
        assert!(app.overlay.is_none());
        app.handle_key(KeyEvent::new(KeyCode::Char(','), KeyModifiers::CONTROL));
        assert!(matches!(app.overlay, Some(Overlay::Settings(_))));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.overlay.is_none());
    }

    #[test]
    fn rail_overlay_cycles_forward_and_back_across_four_tabs() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.open_rail(RailTab::Agents);
        assert!(matches!(
            app.overlay,
            Some(Overlay::Rail(RailState {
                tab: RailTab::Agents
            }))
        ));
        app.handle_key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE));
        assert!(matches!(
            app.overlay,
            Some(Overlay::Rail(RailState {
                tab: RailTab::Todos
            }))
        ));
        app.handle_key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE));
        assert!(matches!(
            app.overlay,
            Some(Overlay::Rail(RailState {
                tab: RailTab::Tools
            }))
        ));
        // Wraps forward to the first tab.
        app.handle_key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE));
        assert!(matches!(
            app.overlay,
            Some(Overlay::Rail(RailState {
                tab: RailTab::Agents
            }))
        ));
        // `[` goes backwards, wrapping past the first tab to the last.
        app.handle_key(KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE));
        assert!(matches!(
            app.overlay,
            Some(Overlay::Rail(RailState {
                tab: RailTab::Tools
            }))
        ));
        app.handle_key(KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE));
        assert!(matches!(
            app.overlay,
            Some(Overlay::Rail(RailState { tab: RailTab::Diff }))
        ));
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE));
        assert!(matches!(
            app.overlay,
            Some(Overlay::Rail(RailState {
                tab: RailTab::Todos
            }))
        ));
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(
            app.overlay,
            Some(Overlay::Rail(RailState { tab: RailTab::Diff }))
        ));
    }

    #[test]
    fn alt_digits_select_rail_tabs_in_panes_and_in_the_overlay() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Panes;

        app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::ALT));
        assert_eq!(app.rail_tab, RailTab::Todos);
        app.handle_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::ALT));
        assert_eq!(app.rail_tab, RailTab::Tools);

        app.open_rail(RailTab::Agents);
        app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::ALT));
        assert_eq!(app.rail_tab, RailTab::Diff);
        assert!(matches!(
            app.overlay,
            Some(Overlay::Rail(RailState { tab: RailTab::Diff }))
        ));
    }

    #[test]
    fn alt_digits_are_ignored_outside_panes() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::ALT));
        assert_eq!(app.rail_tab, RailTab::Agents);
    }

    #[test]
    fn rail_overlay_navigates_and_expands_the_agents_tab() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        for name in ["one", "two", "three"] {
            app.agents.update(
                name.to_string(),
                SubagentState::Finished,
                None,
                Some(name.to_string()),
            );
        }
        app.agents.cursor = 0;
        app.config.tui.vim_nav = true;
        app.open_rail(RailTab::Agents);

        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(app.agents.cursor, 1);
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.agents.cursor, 2);
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        assert_eq!(app.agents.cursor, 1);
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.agents.cursor, 0);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.agents.entries[0].expanded);

        // j/k stay literal when vim navigation is off.
        app.config.tui.vim_nav = false;
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(app.agents.cursor, 0);
    }

    #[test]
    fn builtin_commands_cover_documented_slash_commands() {
        let names: Vec<&str> = builtin_slash_commands()
            .into_iter()
            .map(|(name, _, _)| name)
            .collect();
        for name in [
            "rename",
            "compact",
            "continue",
            "hooks",
            "commands",
            "skills",
            "agents",
            "provider",
            "processes",
            "reload",
            "density",
        ] {
            assert!(names.contains(&name), "missing /{name}");
        }
        // These used to be advertised but fell through to "Unknown command".
        for removed in ["system", "tools", "cwd", "history"] {
            assert!(!names.contains(&removed), "unexpected /{removed} in picker");
        }
    }

    #[test]
    fn drag_selection_captures_visible_transcript_text() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        app.chat.push_user("select this transcript line");
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let area = app.text_areas[0];
        let row = (area.top()..area.bottom())
            .find(|&y| {
                (area.left()..area.right()).any(|x| {
                    terminal.backend().buffer()[(x, y)].symbol() == "s"
                        && (x..area.right())
                            .take(6)
                            .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                            .collect::<String>()
                            == "select"
                })
            })
            .expect("transcript row with selection text");
        app.begin_selection(area.left(), row);
        app.extend_selection(area.right().saturating_sub(1), row);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let selection = app.selection.expect("active selection");
        let snapshot = app.selection_snapshot.as_ref().expect("snapshot");
        let text = selection.text(snapshot);
        assert!(text.contains("select this transcript line"), "{text}");
    }

    fn seed_two_turns(app: &mut App) {
        app.chat.push_user("first question");
        app.chat.append_delta("first answer");
        app.chat.end_streaming();
        app.chat.push_user("second question");
        app.chat.append_delta("second answer");
        app.chat.end_streaming();
    }

    #[test]
    fn bracket_keys_focus_turns_and_clamp() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        seed_two_turns(&mut app);
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let first = app
            .chat
            .items
            .iter()
            .position(|item| matches!(item, ChatItem::User(_)))
            .unwrap();
        let last = app
            .chat
            .items
            .iter()
            .rposition(|item| matches!(item, ChatItem::User(_)))
            .unwrap();
        app.chat_insert = false;

        app.handle_key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE));
        assert_eq!(app.chat.focus, Some(first));
        app.handle_key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE));
        assert_eq!(app.chat.focus, Some(last));
        app.handle_key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE));
        assert_eq!(app.chat.focus, Some(last), "next clamps at the last turn");
        app.handle_key(KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE));
        assert_eq!(app.chat.focus, Some(first));
        app.handle_key(KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE));
        assert_eq!(
            app.chat.focus,
            Some(first),
            "previous clamps at the first turn"
        );

        // Esc clears focus first; a second Esc returns to insert.
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.chat.focus, None);
        assert!(!app.chat_insert);
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.chat_insert);
    }

    #[test]
    fn clicking_a_turn_focuses_it_but_dragging_does_not() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        seed_two_turns(&mut app);
        let second = app
            .chat
            .items
            .iter()
            .rposition(|item| matches!(item, ChatItem::User(_)))
            .unwrap();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let (start, _) = app.chat.turn_line_range(second).unwrap();
        let area = app.transcript_area;
        let row = area.y + (start - app.chat.scroll as usize) as u16;
        let column = area.x + 2;
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.handle_mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            });
        }
        assert_eq!(app.chat.focus, Some(second));

        app.chat.focus = None;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: column + 5,
            row,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: column + 5,
            row,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.chat.focus, None, "a drag selects text instead");
    }

    #[test]
    fn y_and_shift_y_copy_the_focused_turn_and_fall_back() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        app.chat_insert = false;
        app.chat.push_user("first question");
        app.chat
            .append_delta("answer\n\n```rust\nfn main() {}\n```\n");
        app.chat.end_streaming();
        let mut tool = crate::ui::chat::ToolLogEntry::new("t1", "run_shell", r#"{"command":"ls"}"#);
        tool.finish("ok".to_string(), false, Some(1), Some(0));
        app.tools.push(tool);
        app.chat.push_tool(0);
        let first = app
            .chat
            .items
            .iter()
            .position(|item| matches!(item, ChatItem::User(_)))
            .unwrap();
        app.chat.focus = Some(first);

        let expected = app
            .chat
            .turn_text(first, &app.tools)
            .unwrap()
            .chars()
            .count();
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.text.contains(&format!("{expected} chars"))),
            "expected the focused turn text: {:?}",
            app.toast.as_ref().map(|toast| &toast.text)
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::NONE));
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.text.contains("Copied")),
            "expected the code block copy"
        );

        // A second turn without a code block notifies instead of copying.
        app.chat.push_user("second question");
        app.chat.append_delta("no fences here");
        app.chat.end_streaming();
        let second = app.chat.items.len() - 2;
        app.chat.focus = Some(second);
        app.handle_key(KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::NONE));
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.text.contains("No code block")),
            "{:?}",
            app.toast.as_ref().map(|toast| &toast.text)
        );

        // With no focus, `y` keeps the last-error fallback.
        app.chat.focus = None;
        app.chat.push_error("boom");
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.text.contains("Copied")),
            "expected the error copy fallback"
        );
    }

    #[test]
    fn q_quotes_the_focused_turn_into_the_composer() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        app.chat_insert = false;
        app.chat.push_user("quote me");
        app.chat.append_delta("the answer");
        app.chat.end_streaming();
        let first = app
            .chat
            .items
            .iter()
            .position(|item| matches!(item, ChatItem::User(_)))
            .unwrap();
        app.chat.focus = Some(first);
        app.handle_key(KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::NONE));
        let value = app.input.value();
        assert!(value.starts_with("> quote me"), "{value}");
        assert!(value.contains("> the answer"), "{value}");
        assert!(value.ends_with("\n\n"), "{value}");
        assert!(app.chat_insert);

        app.chat_insert = false;
        app.chat.focus = None;
        app.handle_key(KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::NONE));
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.text.contains("Focus a turn")),
            "{:?}",
            app.toast.as_ref().map(|toast| &toast.text)
        );
    }

    #[test]
    fn o_toggles_only_the_focused_turns_tool_cards() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        app.chat_insert = false;
        app.chat.push_user("first question");
        app.chat.append_delta("first answer");
        app.chat.end_streaming();
        let mut first =
            crate::ui::chat::ToolLogEntry::new("t1", "run_shell", r#"{"command":"ls"}"#);
        first.finish("ok".to_string(), false, Some(1), Some(0));
        app.tools.push(first);
        app.chat.push_tool(0);
        app.chat.push_user("second question");
        app.chat.append_delta("second answer");
        app.chat.end_streaming();
        let mut second =
            crate::ui::chat::ToolLogEntry::new("t2", "run_shell", r#"{"command":"pwd"}"#);
        second.finish("ok".to_string(), false, Some(1), Some(0));
        app.tools.push(second);
        app.chat.push_tool(1);

        let first = app
            .chat
            .items
            .iter()
            .position(|item| matches!(item, ChatItem::User(_)))
            .unwrap();
        app.chat.focus = Some(first);
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE));
        assert!(app.tools[0].expanded);
        assert!(!app.tools[1].expanded);

        app.chat.focus = None;
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE));
        assert!(
            app.tools[1].expanded,
            "unfocused `o` toggles the latest tool"
        );
    }

    #[test]
    fn search_overlay_updates_incrementally_and_enter_jumps() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        for index in 0..30 {
            app.chat.push_info(format!("filler line {index}"));
        }
        app.chat.push_user("alpha needle one");
        app.chat.append_delta("reply needle two");
        app.chat.end_streaming();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();

        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        assert!(matches!(app.overlay, Some(Overlay::Search(_))));
        for ch in "needle".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let Some(Overlay::Search(state)) = &app.overlay else {
            panic!("expected search overlay");
        };
        assert!(state.matches.len() >= 2, "{:?}", state.matches.len());
        assert_eq!(state.selected, 0);
        let first = state.matches[0].line;
        assert_eq!(app.chat.search_active_line(), Some(first));
        assert_eq!(app.last_search.as_deref(), Some("needle"));

        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let Some(Overlay::Search(state)) = &app.overlay else {
            panic!("expected search overlay");
        };
        let second = state.matches[1].line;
        assert_eq!(state.selected, 1);
        assert_eq!(app.chat.search_active_line(), Some(second));

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.overlay.is_none());
        assert_eq!(app.chat.search_active_line(), Some(second));
        assert!(!app.chat.search_highlight().is_empty());
    }

    #[test]
    fn search_escape_restores_scroll_and_clears_the_highlight() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        for index in 0..40 {
            app.chat.push_info(format!("needle filler {index}"));
        }
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        app.chat.scroll = 3;
        app.chat.auto_scroll = false;

        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        for ch in "needle".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.overlay.is_none());
        assert_eq!(app.chat.scroll, 3);
        assert!(app.chat.search_highlight().is_empty());
    }

    #[test]
    fn slash_search_prefills_the_overlay_and_n_navigates_matches() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.config.tui.layout = crate::config::LayoutMode::Focus;
        app.chat.push_user("needle one");
        app.chat.append_delta("needle two");
        app.chat.end_streaming();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();

        app.input.set("/search needle");
        app.submit_input();
        let Some(Overlay::Search(state)) = &app.overlay else {
            panic!("expected prefilled search overlay");
        };
        assert_eq!(state.input.value(), "needle");
        assert!(state.matches.len() >= 2);

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.chat_insert = false;
        let first = app.chat.search_active_line();
        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        let next = app.chat.search_active_line();
        assert_ne!(next, first, "n moves to the next match");
        app.handle_key(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::NONE));
        assert_eq!(
            app.chat.search_active_line(),
            first,
            "N returns to the previous match"
        );
    }

    #[test]
    fn panes_startup_keeps_hints_out_of_the_transcript() {
        let dir = tempdir().unwrap();
        let mut config = Config::default();
        config.tui.layout = crate::config::LayoutMode::Panes;
        let ctx = ToolContext::from_config(dir.path(), &config.tools).unwrap();
        let (command_tx, _command_rx) = mpsc::unbounded_channel();
        let (_ui_tx, ui_rx) = mpsc::unbounded_channel();
        let app = App::new(
            config,
            dir.path().join("config.toml"),
            ctx,
            "ollama".to_string(),
            "qwen3.5:9b".to_string(),
            None,
            Bootstrap::default(),
            command_tx,
            ui_rx,
        );
        let text = app.chat.transcript_text(&app.tools);
        assert!(!text.contains("Ctrl+K: palette"), "{text}");
        assert!(!text.contains(env!("CARGO_PKG_VERSION")), "{text}");
    }

    #[test]
    fn theme_picker_previews_and_esc_reverts() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.input.set("/theme");
        app.submit_input();
        let Some(Overlay::Theme(state)) = &app.overlay else {
            panic!("expected theme picker");
        };
        assert_eq!(state.names[state.selected], "mono-dark");
        assert_eq!(state.selected, 1, "auto then the current theme");

        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        if !app.plain_active() {
            assert_eq!(app.theme.name, "mono-light");
        }
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.overlay.is_none());
        if !app.plain_active() {
            assert_eq!(app.theme.name, "mono-dark");
        }
        assert!(
            !app.config_path.exists(),
            "preview must not write the config"
        );
    }

    #[test]
    fn theme_picker_enter_persists_through_config_updater() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        let config_path = app.config_path.clone();
        std::fs::write(
            &config_path,
            "[general]\n# keep\ntheme = \"mono-dark\"  # old\nmodel = \"x\"\n\n[tui]\nmouse = true\n",
        )
        .unwrap();
        app.open_theme_picker();
        for _ in 0..3 {
            app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        if !app.plain_active() {
            assert_eq!(app.theme.name, "tokyo-night");
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.overlay.is_none());
        assert_eq!(app.config.general.theme, "tokyo-night");
        let text = std::fs::read_to_string(&config_path).unwrap();
        assert!(text.contains("# keep"));
        assert!(text.contains("theme = \"tokyo-night\"  # old"));
        assert!(text.contains("model = \"x\""));
        assert!(text.contains("colorblind_diff = false"));
        assert!(text.contains("[tui]\ncolorblind_diff = false\nmouse = true"));
    }

    #[test]
    fn theme_picker_colorblind_toggle_previews_and_persists() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        let config_path = app.config_path.clone();
        std::fs::write(&config_path, "[general]\ntheme = \"mono-dark\"\n").unwrap();

        app.open_theme_picker();
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        if let Some(Overlay::Theme(state)) = &app.overlay {
            assert!(state.colorblind);
        } else {
            panic!("theme picker closed");
        }
        if !app.plain_active() {
            assert_eq!(app.theme.palette.diff_added, Color::Rgb(86, 182, 242));
        }

        // Esc restores the original colorblind choice.
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.config.tui.colorblind_diff);
        if !app.plain_active() {
            assert_ne!(app.theme.palette.diff_added, Color::Rgb(86, 182, 242));
        }

        app.open_theme_picker();
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.config.tui.colorblind_diff);
        if !app.plain_active() {
            assert_eq!(app.theme.palette.diff_added, Color::Rgb(86, 182, 242));
        }
        let text = std::fs::read_to_string(&config_path).unwrap();
        assert!(text.contains("colorblind_diff = true"));
        assert!(text.contains("[tui]\ncolorblind_diff = true"));
    }

    #[test]
    fn slash_theme_name_persists_and_validates() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        let config_path = app.config_path.clone();
        std::fs::write(&config_path, "[general]\ntheme = \"mono-dark\"\n").unwrap();

        app.input.set("/theme dracula");
        app.submit_input();
        assert_eq!(app.config.general.theme, "dracula");
        if !app.plain_active() {
            assert_eq!(app.theme.name, "dracula");
        }
        let text = std::fs::read_to_string(&config_path).unwrap();
        assert!(text.contains("theme = \"dracula\""));

        app.input.set("/theme not-a-theme");
        app.submit_input();
        assert_eq!(app.config.general.theme, "dracula");
    }

    #[test]
    fn palette_theme_action_opens_the_picker() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        assert!(
            app.actions()
                .iter()
                .any(|action| matches!(action, Action::PickTheme))
        );
        app.perform_action(Action::PickTheme);
        assert!(matches!(app.overlay, Some(Overlay::Theme(_))));
    }

    #[test]
    fn theme_picker_renders_title_list_note_and_help() {
        let dir = tempdir().unwrap();
        let (mut app, _rx) = test_app(dir.path());
        app.open_theme_picker();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("Themes"), "{text}");
        assert!(text.contains("mono-dark"), "{text}");
        assert!(text.contains("colorblind diff: off"), "{text}");
        assert!(text.contains("Enter save"), "{text}");
        assert!(text.contains("Esc cancel"), "{text}");
    }
}
