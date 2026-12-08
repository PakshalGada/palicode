//! Subagent sidebar: live status reported through the event bus.

use crate::event::SubagentState;
use crate::ui::theme::Theme;
use crate::ui::util::truncate_chars;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct SubagentEntry {
    /// Stable identity: the agent id when known, else its description.
    pub key: String,
    pub description: String,
    pub state: SubagentState,
    pub message: Option<String>,
    pub started: Instant,
    pub transcript: Vec<String>,
    pub transcript_path: Option<String>,
    pub expanded: bool,
}

#[derive(Debug, Default)]
pub struct AgentPane {
    pub entries: Vec<SubagentEntry>,
    pub cursor: usize,
    pub scroll: u16,
    pub viewport_height: u16,
    entry_lines: Vec<usize>,
}

impl AgentPane {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(
        &mut self,
        description: String,
        state: SubagentState,
        message: Option<String>,
        id: Option<String>,
    ) {
        // Lifecycle events carry the agent id when the publisher knows it, so
        // identical descriptions do not collapse into one entry. Events
        // without an id fall back to description keying.
        let key = id.clone().unwrap_or_else(|| description.clone());
        let index = self
            .entries
            .iter()
            .position(|entry| entry.key == key)
            .or_else(|| {
                // Without an id, lifecycle events must find the entry created
                // by Started (which may be keyed by id) by description.
                if id.is_none() {
                    self.entries
                        .iter()
                        .position(|entry| {
                            entry.description == description
                                && entry.state == SubagentState::Started
                        })
                        .or_else(|| {
                            self.entries
                                .iter()
                                .position(|entry| entry.description == description)
                        })
                } else {
                    None
                }
            });
        if let Some(index) = index {
            let entry = &mut self.entries[index];
            if id.is_some() {
                entry.key = key;
            }
            entry.state = state;
            if message.is_some() {
                entry.message = message;
            }
        } else {
            self.entries.push(SubagentEntry {
                key,
                description,
                state,
                message,
                started: Instant::now(),
                transcript: Vec::new(),
                transcript_path: None,
                expanded: false,
            });
            self.cursor = self.entries.len().saturating_sub(1);
        }
    }

    /// Live progress line for a running entry. Unlike `update` it never
    /// changes state, creates an entry, or overwrites the final summary —
    /// it only refreshes the message shown while the child runs.
    pub fn activity(&mut self, id: Option<String>, description: &str, line: String) {
        let key = id.clone().unwrap_or_else(|| description.to_string());
        let index = self
            .entries
            .iter()
            .position(|entry| entry.key == key)
            .or_else(|| {
                self.entries
                    .iter()
                    .position(|entry| entry.description == description)
            });
        if let Some(index) = index {
            let entry = &mut self.entries[index];
            if id.is_some() {
                entry.key = key;
            }
            entry.message = Some(line);
        }
    }

    pub fn set_transcript(
        &mut self,
        id: Option<String>,
        description: String,
        lines: Vec<String>,
        path: Option<String>,
    ) {
        let key = id.clone().unwrap_or_else(|| description.clone());
        let index = self
            .entries
            .iter()
            .position(|entry| entry.key == key)
            .or_else(|| {
                self.entries
                    .iter()
                    .position(|entry| entry.description == description)
            });
        if let Some(index) = index {
            let entry = &mut self.entries[index];
            if id.is_some() {
                entry.key = key;
            }
            entry.transcript = lines;
            entry.transcript_path = path;
        } else {
            self.entries.push(SubagentEntry {
                key,
                description,
                state: SubagentState::Finished,
                message: None,
                started: Instant::now(),
                transcript: lines,
                transcript_path: path,
                expanded: false,
            });
            self.cursor = self.entries.len().saturating_sub(1);
        }
    }

    pub fn toggle_expanded(&mut self) {
        if let Some(entry) = self.entries.get_mut(self.cursor) {
            entry.expanded = !entry.expanded;
        }
    }

    pub fn move_cursor(&mut self, delta: isize) {
        if self.entries.is_empty() {
            self.cursor = 0;
            return;
        }
        let max = self.entries.len() - 1;
        self.cursor = (self.cursor as isize + delta).clamp(0, max as isize) as usize;
    }

    pub fn build_lines(&mut self, width: u16, theme: &Theme) -> Vec<Line<'static>> {
        let palette = theme.palette;
        let mut lines = Vec::new();
        self.entry_lines.clear();

        if self.entries.is_empty() {
            lines.push(Line::from(Span::styled("No subagents yet.", theme.dim())));
            lines.push(Line::from(Span::styled(
                "The model can call task for research; worktree agents may mutate their own copy.",
                theme.dim(),
            )));
            return lines;
        }

        for (index, entry) in self.entries.iter().enumerate() {
            self.entry_lines.push(lines.len());
            let (icon, color) = match entry.state {
                SubagentState::Started => (theme.glyphs.running, palette.warning),
                SubagentState::Finished => (theme.glyphs.ok, palette.success),
                SubagentState::Failed => (theme.glyphs.fail, palette.error),
            };
            let elapsed = entry.started.elapsed().as_secs();
            let suffix = match entry.state {
                SubagentState::Started => format!("  {elapsed}s"),
                _ => String::new(),
            };
            let selected = index == self.cursor;
            let base = if selected {
                Style::default().bg(palette.selection_bg)
            } else {
                Style::default()
            };
            lines.push(Line::from(vec![
                Span::styled(format!("{icon} "), base.fg(color)),
                Span::styled(
                    truncate_chars(&entry.description, width.saturating_sub(4) as usize),
                    base.fg(palette.fg),
                ),
                Span::styled(suffix, base.fg(palette.dim)),
            ]));
            if let Some(message) = &entry.message {
                lines.push(Line::from(Span::styled(
                    format!(
                        "  {}",
                        truncate_chars(message, width.saturating_sub(2) as usize)
                    ),
                    Style::default().fg(palette.dim),
                )));
            }
            if entry.expanded {
                if let Some(path) = &entry.transcript_path {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "  transcript: {}",
                            truncate_chars(path, width.saturating_sub(14) as usize)
                        ),
                        Style::default().fg(palette.dim),
                    )));
                }
                for line in entry.transcript.iter().take(120) {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "  {}",
                            truncate_chars(line, width.saturating_sub(2) as usize)
                        ),
                        Style::default().fg(palette.fg),
                    )));
                }
            }
        }
        lines
    }

    pub fn ensure_cursor_visible(&mut self, viewport_height: u16) {
        if self.entry_lines.is_empty() {
            self.scroll = 0;
            return;
        }
        let line = self
            .entry_lines
            .get(self.cursor)
            .copied()
            .unwrap_or(0)
            .min(u16::MAX as usize) as u16;
        let height = viewport_height.max(1);
        if line < self.scroll {
            self.scroll = line;
        } else if line >= self.scroll + height {
            self.scroll = line + 1 - height;
        }
    }

    pub fn hint(&self, theme: &Theme) -> Line<'static> {
        let running = self
            .entries
            .iter()
            .filter(|entry| entry.state == SubagentState::Started)
            .count();
        let text = if running > 0 {
            format!("{running} running · j/k select · Enter expand")
        } else {
            format!("{} total · j/k select · Enter expand", self.entries.len())
        };
        Line::from(Span::styled(
            truncate_chars(&text, 60),
            Style::default()
                .fg(theme.palette.dim)
                .add_modifier(Modifier::DIM),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_transcripts_for_the_selected_agent() {
        let mut pane = AgentPane::new();
        pane.update(
            "reviewer".to_string(),
            SubagentState::Finished,
            Some("done".to_string()),
            None,
        );
        pane.set_transcript(
            Some("agent_1".to_string()),
            "reviewer".to_string(),
            vec![
                "user: check auth".to_string(),
                "assistant: looks good".to_string(),
            ],
            Some("/tmp/reviewer.json".to_string()),
        );
        pane.toggle_expanded();
        assert!(pane.entries[0].expanded);
        let theme = Theme::from_name("mono-dark");
        let lines = pane.build_lines(80, &theme);
        let text = lines
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("looks good"));
    }

    #[test]
    fn updates_existing_subagents_by_key() {
        let mut pane = AgentPane::new();
        pane.update("research".to_string(), SubagentState::Started, None, None);
        pane.update(
            "research".to_string(),
            SubagentState::Finished,
            Some("done".to_string()),
            None,
        );
        assert_eq!(pane.entries.len(), 1);
        assert_eq!(pane.entries[0].state, SubagentState::Finished);
        assert_eq!(pane.entries[0].message.as_deref(), Some("done"));
    }

    #[test]
    fn activity_refreshes_the_live_line_without_changing_state() {
        let mut pane = AgentPane::new();
        pane.update(
            "research".to_string(),
            SubagentState::Started,
            None,
            Some("agent_1".to_string()),
        );
        pane.activity(
            Some("agent_1".to_string()),
            "research",
            "→ grep \"config\"".to_string(),
        );
        assert_eq!(pane.entries.len(), 1);
        assert_eq!(pane.entries[0].state, SubagentState::Started);
        assert_eq!(
            pane.entries[0].message.as_deref(),
            Some("→ grep \"config\"")
        );
        // Activity for an unknown entry must not create one.
        pane.activity(
            Some("agent_9".to_string()),
            "other",
            "→ read_file".to_string(),
        );
        assert_eq!(pane.entries.len(), 1);
    }

    #[test]
    fn keeps_same_description_with_different_ids_separate() {
        let mut pane = AgentPane::new();
        pane.update(
            "research".to_string(),
            SubagentState::Started,
            None,
            Some("agent_1".to_string()),
        );
        pane.update(
            "research".to_string(),
            SubagentState::Started,
            None,
            Some("agent_2".to_string()),
        );
        assert_eq!(pane.entries.len(), 2);
        assert_eq!(pane.entries[0].key, "agent_1");
        assert_eq!(pane.entries[1].key, "agent_2");
        assert_eq!(pane.entries[0].description, "research");

        // Lifecycle updates carrying ids must land on their own entry.
        pane.update(
            "research".to_string(),
            SubagentState::Finished,
            Some("done".to_string()),
            Some("agent_1".to_string()),
        );
        pane.update(
            "research".to_string(),
            SubagentState::Failed,
            Some("boom".to_string()),
            Some("agent_2".to_string()),
        );
        assert_eq!(pane.entries.len(), 2);
        assert_eq!(pane.entries[0].state, SubagentState::Finished);
        assert_eq!(pane.entries[0].message.as_deref(), Some("done"));
        assert_eq!(pane.entries[1].state, SubagentState::Failed);
        assert_eq!(pane.entries[1].message.as_deref(), Some("boom"));

        pane.set_transcript(
            Some("agent_1".to_string()),
            "research".to_string(),
            vec!["assistant: first".to_string()],
            None,
        );
        pane.set_transcript(
            Some("agent_2".to_string()),
            "research".to_string(),
            vec!["assistant: second".to_string()],
            None,
        );
        assert_eq!(pane.entries.len(), 2);
        assert_eq!(pane.entries[0].transcript, vec!["assistant: first"]);
        assert_eq!(pane.entries[1].transcript, vec!["assistant: second"]);
    }

    #[test]
    fn idless_lifecycle_events_fall_back_to_description() {
        let mut pane = AgentPane::new();
        pane.update(
            "research".to_string(),
            SubagentState::Started,
            None,
            Some("agent_1".to_string()),
        );
        pane.update(
            "research".to_string(),
            SubagentState::Finished,
            Some("done".to_string()),
            None,
        );
        assert_eq!(pane.entries.len(), 1);
        assert_eq!(pane.entries[0].key, "agent_1");
        assert_eq!(pane.entries[0].state, SubagentState::Finished);
    }
}
