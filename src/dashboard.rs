//! Live multi-session dashboard (`palicode dashboard`).

use crate::background::{NewSessionOptions, SessionManager, SessionSnapshot, SessionStatus};
use crate::remote::RemoteClient;
use crate::ui::TerminalGuard;
use crate::ui::util::TextInput;
use anyhow::Result;
use async_trait::async_trait;
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState, Wrap};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::interval;

#[async_trait]
pub trait DashboardBackend: Send + Sync {
    async fn list(&self) -> Result<Vec<SessionSnapshot>>;
    async fn create(&self) -> Result<SessionSnapshot>;
    async fn enqueue(&self, id: &str, prompt: &str) -> Result<()>;
    async fn interrupt(&self, id: &str) -> Result<()>;
    async fn remove(&self, id: &str) -> Result<()>;
    async fn set_goal(&self, id: &str, objective: &str, max_rounds: usize) -> Result<()>;
    async fn clear_goal(&self, id: &str) -> Result<()>;

    async fn pause_goal(&self, _id: &str) -> Result<()> {
        anyhow::bail!("this dashboard backend does not support pausing goals")
    }

    async fn resume_goal(&self, _id: &str) -> Result<()> {
        anyhow::bail!("this dashboard backend does not support resuming goals")
    }

    async fn stop_goal(&self, _id: &str) -> Result<()> {
        anyhow::bail!("this dashboard backend does not support stopping goals")
    }

    async fn set_pinned(&self, _id: &str, _pinned: bool) -> Result<()> {
        anyhow::bail!("this dashboard backend does not support pinning")
    }

    async fn set_archived(&self, _id: &str, _archived: bool) -> Result<()> {
        anyhow::bail!("this dashboard backend does not support archiving")
    }

    async fn rename(&self, _id: &str, _title: &str) -> Result<()> {
        anyhow::bail!("this dashboard backend does not support renaming")
    }
}

#[async_trait]
impl DashboardBackend for SessionManager {
    async fn list(&self) -> Result<Vec<SessionSnapshot>> {
        Ok(SessionManager::list(self).await)
    }

    async fn create(&self) -> Result<SessionSnapshot> {
        self.create_session(NewSessionOptions::default()).await
    }

    async fn enqueue(&self, id: &str, prompt: &str) -> Result<()> {
        self.enqueue(id, prompt).await
    }

    async fn interrupt(&self, id: &str) -> Result<()> {
        self.interrupt(id).await
    }

    async fn remove(&self, id: &str) -> Result<()> {
        self.remove(id).await
    }

    async fn set_goal(&self, id: &str, objective: &str, max_rounds: usize) -> Result<()> {
        self.set_goal(id, objective, max_rounds).await
    }

    async fn clear_goal(&self, id: &str) -> Result<()> {
        self.clear_goal(id).await
    }

    async fn pause_goal(&self, id: &str) -> Result<()> {
        SessionManager::pause_goal(self, id).await
    }

    async fn resume_goal(&self, id: &str) -> Result<()> {
        SessionManager::resume_goal(self, id).await
    }

    async fn stop_goal(&self, id: &str) -> Result<()> {
        SessionManager::stop_goal(self, id).await
    }

    async fn set_pinned(&self, id: &str, pinned: bool) -> Result<()> {
        SessionManager::set_pinned(self, id, pinned).await
    }

    async fn set_archived(&self, id: &str, archived: bool) -> Result<()> {
        SessionManager::set_archived(self, id, archived).await
    }

    async fn rename(&self, id: &str, title: &str) -> Result<()> {
        SessionManager::rename(self, id, title).await
    }
}

#[async_trait]
impl DashboardBackend for RemoteClient {
    async fn list(&self) -> Result<Vec<SessionSnapshot>> {
        self.list_sessions().await
    }

    async fn create(&self) -> Result<SessionSnapshot> {
        self.create_session().await
    }

    async fn enqueue(&self, id: &str, prompt: &str) -> Result<()> {
        self.enqueue(id, prompt).await.map(|_| ())
    }

    async fn interrupt(&self, id: &str) -> Result<()> {
        self.interrupt(id).await.map(|_| ())
    }

    async fn remove(&self, id: &str) -> Result<()> {
        self.delete(id).await.map(|_| ())
    }

    async fn set_goal(&self, id: &str, objective: &str, max_rounds: usize) -> Result<()> {
        self.set_goal(id, objective, max_rounds).await.map(|_| ())
    }

    async fn clear_goal(&self, id: &str) -> Result<()> {
        self.clear_goal(id).await.map(|_| ())
    }

    async fn pause_goal(&self, id: &str) -> Result<()> {
        RemoteClient::pause_goal(self, id).await.map(|_| ())
    }

    async fn resume_goal(&self, id: &str) -> Result<()> {
        RemoteClient::resume_goal(self, id).await.map(|_| ())
    }

    async fn stop_goal(&self, id: &str) -> Result<()> {
        RemoteClient::stop_goal(self, id).await.map(|_| ())
    }

    async fn set_pinned(&self, id: &str, pinned: bool) -> Result<()> {
        RemoteClient::set_pinned(self, id, pinned).await.map(|_| ())
    }

    async fn set_archived(&self, id: &str, archived: bool) -> Result<()> {
        RemoteClient::set_archived(self, id, archived)
            .await
            .map(|_| ())
    }

    async fn rename(&self, id: &str, title: &str) -> Result<()> {
        RemoteClient::rename(self, id, title).await.map(|_| ())
    }
}

pub struct DashboardApp {
    sessions: Vec<SessionSnapshot>,
    selected: usize,
    input: TextInput,
    editing: bool,
    goal_editing: bool,
    renaming: bool,
    show_archived: bool,
    show_tasks: bool,
    status: String,
}

impl Default for DashboardApp {
    fn default() -> Self {
        Self {
            sessions: Vec::new(),
            selected: 0,
            input: TextInput::new(),
            editing: false,
            goal_editing: false,
            renaming: false,
            show_archived: false,
            show_tasks: true,
            status: "j/k select · enter/i prompt · p pin · r rename · a archive · v archived · t tasks · g goal · z pause · u resume · s stop · n new · x interrupt · d remove · q quit"
                .to_string(),
        }
    }
}

impl DashboardApp {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn refresh(&mut self, backend: &dyn DashboardBackend) {
        let selected_id = self.selected_id();
        match backend.list().await {
            Ok(mut sessions) => {
                sessions.retain(|session| self.show_archived || !session.archived);
                sessions.sort_by(|left, right| {
                    right
                        .pinned
                        .cmp(&left.pinned)
                        .then(left.created_at.cmp(&right.created_at))
                });
                self.sessions = sessions;
            }
            Err(err) => {
                self.status = format!("refresh failed: {err:#}");
                return;
            }
        }
        if let Some(id) = selected_id
            && let Some(index) = self.sessions.iter().position(|session| session.id == id)
        {
            self.selected = index;
            return;
        }
        self.selected = self.selected.min(self.sessions.len().saturating_sub(1));
    }

    fn selected_id(&self) -> Option<String> {
        self.sessions
            .get(self.selected)
            .map(|session| session.id.clone())
    }

    pub async fn handle_key(
        &mut self,
        key: KeyEvent,
        backend: &dyn DashboardBackend,
    ) -> Result<bool> {
        if key.kind != KeyEventKind::Press {
            return Ok(false);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Ok(true);
        }
        if self.editing {
            match key.code {
                KeyCode::Esc => {
                    self.editing = false;
                    self.goal_editing = false;
                    self.renaming = false;
                    self.input.clear();
                }
                KeyCode::Enter => {
                    let prompt = self.input.take();
                    if !prompt.trim().is_empty()
                        && let Some(id) = self.selected_id()
                    {
                        let result = if self.renaming {
                            backend.rename(&id, &prompt).await
                        } else if self.goal_editing {
                            backend.set_goal(&id, &prompt, 8).await
                        } else {
                            backend.enqueue(&id, &prompt).await
                        };
                        match result {
                            Ok(()) => {
                                self.status = if self.renaming {
                                    "session renamed".to_string()
                                } else if self.goal_editing {
                                    "goal started".to_string()
                                } else {
                                    "prompt queued".to_string()
                                };
                                if self.renaming {
                                    self.refresh(backend).await;
                                }
                            }
                            Err(err) => self.status = format!("{err:#}"),
                        }
                    }
                    self.editing = false;
                    self.goal_editing = false;
                    self.renaming = false;
                }
                KeyCode::Backspace => self.input.backspace(),
                KeyCode::Char(ch)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.input.insert(ch);
                }
                _ => {}
            }
            return Ok(false);
        }

        match key.code {
            KeyCode::Char('q') => return Ok(true),
            KeyCode::Char('j') | KeyCode::Down => {
                if !self.sessions.is_empty() {
                    self.selected = (self.selected + 1).min(self.sessions.len() - 1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
            }
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = self.sessions.len().saturating_sub(1),
            KeyCode::Char('g') => {
                self.editing = true;
                self.goal_editing = true;
                self.input.clear();
                self.status = "goal objective (8 rounds max)".to_string();
            }
            KeyCode::Char('c') => {
                if let Some(id) = self.selected_id() {
                    match backend.clear_goal(&id).await {
                        Ok(()) => self.status = "goal cleared".to_string(),
                        Err(err) => self.status = format!("{err:#}"),
                    }
                }
            }
            KeyCode::Char('z') => {
                if let Some(id) = self.selected_id() {
                    match backend.pause_goal(&id).await {
                        Ok(()) => self.status = "goal paused".to_string(),
                        Err(err) => self.status = format!("{err:#}"),
                    }
                }
            }
            KeyCode::Char('u') => {
                if let Some(id) = self.selected_id() {
                    match backend.resume_goal(&id).await {
                        Ok(()) => self.status = "goal resumed".to_string(),
                        Err(err) => self.status = format!("{err:#}"),
                    }
                }
            }
            KeyCode::Char('s') => {
                if let Some(id) = self.selected_id() {
                    match backend.stop_goal(&id).await {
                        Ok(()) => self.status = "goal stopped".to_string(),
                        Err(err) => self.status = format!("{err:#}"),
                    }
                }
            }
            KeyCode::Char('i') | KeyCode::Enter => {
                self.editing = true;
                self.goal_editing = false;
                self.input.clear();
                self.status = "type a prompt for the selected session".to_string();
            }
            KeyCode::Char('n') => match backend.create().await {
                Ok(session) => {
                    self.status = format!("created {}", session.title);
                    self.refresh(backend).await;
                    if let Some(index) = self
                        .sessions
                        .iter()
                        .position(|candidate| candidate.id == session.id)
                    {
                        self.selected = index;
                    }
                }
                Err(err) => self.status = format!("create failed: {err:#}"),
            },
            KeyCode::Char('x') => {
                if let Some(id) = self.selected_id() {
                    match backend.interrupt(&id).await {
                        Ok(()) => self.status = "interrupt requested".to_string(),
                        Err(err) => self.status = format!("{err:#}"),
                    }
                }
            }
            KeyCode::Char('d') => {
                if let Some(id) = self.selected_id() {
                    match backend.remove(&id).await {
                        Ok(()) => {
                            self.status = "session removed".to_string();
                            self.refresh(backend).await;
                        }
                        Err(err) => self.status = format!("{err:#}"),
                    }
                }
            }
            KeyCode::Char('p') => {
                if let Some(id) = self.selected_id()
                    && let Some(session) = self.sessions.iter().find(|session| session.id == id)
                {
                    let pinned = !session.pinned;
                    match backend.set_pinned(&id, pinned).await {
                        Ok(()) => {
                            self.status = if pinned {
                                "session pinned".to_string()
                            } else {
                                "session unpinned".to_string()
                            };
                            self.refresh(backend).await;
                        }
                        Err(err) => self.status = format!("{err:#}"),
                    }
                }
            }
            KeyCode::Char('r') => {
                if let Some(session) = self.sessions.get(self.selected) {
                    self.input = TextInput::with_value(session.title.clone());
                    self.renaming = true;
                    self.editing = true;
                    self.goal_editing = false;
                    self.status = "rename session (enter to save)".to_string();
                }
            }
            KeyCode::Char('a') => {
                if let Some(id) = self.selected_id()
                    && let Some(session) = self.sessions.iter().find(|session| session.id == id)
                {
                    let archived = !session.archived;
                    match backend.set_archived(&id, archived).await {
                        Ok(()) => {
                            self.status = if archived {
                                "session archived".to_string()
                            } else {
                                "session unarchived".to_string()
                            };
                            self.refresh(backend).await;
                        }
                        Err(err) => self.status = format!("{err:#}"),
                    }
                }
            }
            KeyCode::Char('v') => {
                self.show_archived = !self.show_archived;
                self.refresh(backend).await;
                self.status = if self.show_archived {
                    "showing archived sessions".to_string()
                } else {
                    "hiding archived sessions".to_string()
                };
            }
            KeyCode::Char('t') => {
                self.show_tasks = !self.show_tasks;
            }
            KeyCode::Char('R') => {
                self.refresh(backend).await;
                self.status = "refreshed".to_string();
            }
            _ => {}
        }
        Ok(false)
    }

    pub fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        let mut constraints = vec![Constraint::Length(1), Constraint::Min(3)];
        if self.show_tasks {
            constraints.push(Constraint::Length(5));
        }
        constraints.push(Constraint::Length(4));
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(area);

        let running = self
            .sessions
            .iter()
            .filter(|session| session.status == SessionStatus::Running)
            .count();
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    " palicode dashboard ",
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!(
                    "  {} sessions · {} running · {} need attention",
                    self.sessions.len(),
                    running,
                    self.sessions
                        .iter()
                        .filter(|session| session.status == SessionStatus::Failed)
                        .count()
                )),
            ])),
            chunks[0],
        );

        let header = Row::new([
            "STATUS",
            "TITLE",
            "QUEUE",
            "TURNS",
            "GOAL",
            "MODEL",
            "COST",
            "LAST ACTIVITY",
        ])
        .style(Style::default().add_modifier(Modifier::BOLD));
        let rows = self.sessions.iter().map(|session| {
            let color = match session.status {
                SessionStatus::Idle => Color::Green,
                SessionStatus::Running => Color::Yellow,
                SessionStatus::Failed => Color::Red,
                SessionStatus::Stopped => Color::DarkGray,
            };
            Row::new(vec![
                Cell::from(session.status.to_string()).style(Style::default().fg(color)),
                Cell::from(format!(
                    "{}{}{}",
                    if session.pinned { "★ " } else { "" },
                    if session.archived { "▣ " } else { "" },
                    session.title
                )),
                Cell::from(session.queue.to_string()),
                Cell::from(session.turns.to_string()),
                Cell::from(
                    session
                        .goal
                        .as_ref()
                        .map(|goal| format!("{} {}/{}", goal.status, goal.rounds, goal.max_rounds))
                        .unwrap_or_default(),
                ),
                Cell::from(session.model.clone()),
                Cell::from(
                    session
                        .last_turn
                        .as_ref()
                        .map(|turn| format!("${:.3}", turn.cost_usd))
                        .unwrap_or_else(|| "—".to_string()),
                ),
                Cell::from(crate::util::text::one_line(&session.last_activity, 100)),
            ])
        });
        let table = Table::new(
            rows,
            [
                Constraint::Length(8),
                Constraint::Percentage(24),
                Constraint::Length(5),
                Constraint::Length(5),
                Constraint::Length(14),
                Constraint::Length(18),
                Constraint::Length(8),
                Constraint::Min(10),
            ],
        )
        .header(header)
        .block(Block::default().borders(Borders::ALL).title(" sessions "))
        .row_highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
        let mut state = TableState::default();
        if !self.sessions.is_empty() {
            state.select(Some(self.selected.min(self.sessions.len() - 1)));
        }
        frame.render_stateful_widget(table, chunks[1], &mut state);

        if self.show_tasks {
            let details = self.sessions.get(self.selected).map(|session| {
                let goal = session
                    .goal
                    .as_ref()
                    .map(|goal| format!("{} {}/{}", goal.status, goal.rounds, goal.max_rounds))
                    .unwrap_or_else(|| "none".to_string());
                let turn = session
                    .last_turn
                    .as_ref()
                    .map(|turn| {
                        format!(
                            "{} steps · {} tools · ${:.3} · {}",
                            turn.steps,
                            turn.tool_calls,
                            turn.cost_usd,
                            crate::util::text::one_line(&turn.text, 80)
                        )
                    })
                    .unwrap_or_else(|| "no completed turn".to_string());
                format!(
                    "agent {} · model {} · queue {} · turns {}\n\
                     goal: {goal}\n\
                     last turn: {turn}\n\
                     cwd: {}",
                    session.agent, session.model, session.queue, session.turns, session.cwd
                )
            });
            let text = details.unwrap_or_else(|| "no session selected".to_string());
            frame.render_widget(
                Paragraph::new(text)
                    .style(Style::default().fg(Color::Gray))
                    .wrap(Wrap { trim: false })
                    .block(Block::default().borders(Borders::ALL).title(" task ")),
                chunks[2],
            );
        }

        let prompt = if self.editing {
            format!("› {}", self.input.value())
        } else {
            self.status.clone()
        };
        let style = if self.editing {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::Gray)
        };
        frame.render_widget(
            Paragraph::new(prompt)
                .style(style)
                .wrap(Wrap { trim: false })
                .block(Block::default().borders(Borders::TOP)),
            chunks.last().copied().unwrap_or(area),
        );
    }
}

pub async fn run(
    backend: Arc<dyn DashboardBackend>,
    initial_session: Option<String>,
    mouse: bool,
) -> Result<()> {
    let mut guard = TerminalGuard::enter(mouse)?;
    let mut app = DashboardApp::new();
    app.refresh(backend.as_ref()).await;
    if let Some(id) = initial_session
        && let Some(index) = app.sessions.iter().position(|session| session.id == id)
    {
        app.selected = index;
    }
    let mut input = EventStream::new();
    let mut ticker = interval(Duration::from_millis(500));

    loop {
        guard.terminal.draw(|frame| app.draw(frame))?;
        tokio::select! {
            event = input.next() => {
                if let Some(Ok(Event::Key(key))) = event
                    && app.handle_key(key, backend.as_ref()).await?
                {
                    break;
                }
            }
            _ = ticker.tick() => {
                app.refresh(backend.as_ref()).await;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn snapshot(status: SessionStatus) -> SessionSnapshot {
        SessionSnapshot {
            id: "s1".to_string(),
            title: "Session".to_string(),
            provider: "echo".to_string(),
            model: "echo".to_string(),
            cwd: "/tmp".to_string(),
            agent: "build".to_string(),
            status,
            queue: 0,
            turns: 1,
            last_activity: "done".to_string(),
            created_at: 1,
            goal: None,
            last_turn: None,
            pinned: false,
            archived: false,
        }
    }

    struct FakeBackend {
        sessions: std::sync::Mutex<Vec<SessionSnapshot>>,
    }

    #[async_trait]
    impl DashboardBackend for FakeBackend {
        async fn list(&self) -> Result<Vec<SessionSnapshot>> {
            Ok(self.sessions.lock().unwrap().clone())
        }
        async fn create(&self) -> Result<SessionSnapshot> {
            Ok(snapshot(SessionStatus::Idle))
        }
        async fn enqueue(&self, _id: &str, _prompt: &str) -> Result<()> {
            Ok(())
        }
        async fn interrupt(&self, _id: &str) -> Result<()> {
            Ok(())
        }
        async fn remove(&self, _id: &str) -> Result<()> {
            Ok(())
        }
        async fn set_goal(&self, _id: &str, _objective: &str, _max_rounds: usize) -> Result<()> {
            Ok(())
        }
        async fn clear_goal(&self, _id: &str) -> Result<()> {
            Ok(())
        }
        async fn set_pinned(&self, id: &str, pinned: bool) -> Result<()> {
            if let Some(session) = self
                .sessions
                .lock()
                .unwrap()
                .iter_mut()
                .find(|session| session.id == id)
            {
                session.pinned = pinned;
            }
            Ok(())
        }
        async fn set_archived(&self, id: &str, archived: bool) -> Result<()> {
            if let Some(session) = self
                .sessions
                .lock()
                .unwrap()
                .iter_mut()
                .find(|session| session.id == id)
            {
                session.archived = archived;
            }
            Ok(())
        }
        async fn rename(&self, id: &str, title: &str) -> Result<()> {
            if let Some(session) = self
                .sessions
                .lock()
                .unwrap()
                .iter_mut()
                .find(|session| session.id == id)
            {
                session.title = title.to_string();
            }
            Ok(())
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[tokio::test]
    async fn dashboard_pins_renames_and_archives_sessions() {
        let backend = FakeBackend {
            sessions: std::sync::Mutex::new(vec![snapshot(SessionStatus::Idle)]),
        };
        let mut app = DashboardApp::new();
        app.refresh(&backend).await;

        app.handle_key(key(KeyCode::Char('p')), &backend)
            .await
            .unwrap();
        assert!(app.sessions[0].pinned);

        app.handle_key(key(KeyCode::Char('r')), &backend)
            .await
            .unwrap();
        app.handle_key(key(KeyCode::Char('N')), &backend)
            .await
            .unwrap();
        app.handle_key(key(KeyCode::Char('e')), &backend)
            .await
            .unwrap();
        app.handle_key(key(KeyCode::Char('w')), &backend)
            .await
            .unwrap();
        app.handle_key(key(KeyCode::Enter), &backend).await.unwrap();
        assert!(app.sessions[0].title.ends_with("New"));

        app.handle_key(key(KeyCode::Char('a')), &backend)
            .await
            .unwrap();
        assert!(app.sessions.is_empty());
        app.handle_key(key(KeyCode::Char('v')), &backend)
            .await
            .unwrap();
        assert_eq!(app.sessions.len(), 1);
        assert!(app.sessions[0].archived);
    }

    #[test]
    fn dashboard_renders_sessions_and_selection() {
        let mut app = DashboardApp::new();
        app.sessions = vec![
            snapshot(SessionStatus::Running),
            snapshot(SessionStatus::Idle),
        ];
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let text: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("palicode dashboard"));
        assert!(text.contains("Session"));
        assert!(text.contains("running"));
        assert!(text.contains("enter/i prompt"));
    }
}
