//! Chat transcript state and rendering helpers.

use crate::config::ToolDensity;
use crate::provider::Message;
use crate::provider::types::Role;
use crate::ui::markdown::render_markdown;
use crate::ui::math::MathEngine;
use crate::ui::theme::{SyntaxEngine, Theme, ThemeMode};
use crate::ui::tool_line::ToolSummary;
use crate::ui::util::{display_width, wrapped};
use crate::util::text::one_line;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolStatus {
    #[default]
    Running,
    Ok,
    Failed,
}

#[derive(Debug, Clone)]
pub struct ToolLogEntry {
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub output: String,
    pub is_error: bool,
    pub duration_ms: Option<u128>,
    pub expanded: bool,
    pub summary: ToolSummary,
    pub status: ToolStatus,
    pub tail: String,
    pub revision: u64,
    pub exit_code: Option<i64>,
    started_at: Option<std::time::Instant>,
}

impl ToolLogEntry {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        let name = name.into();
        let arguments = arguments.into();
        Self {
            id: id.into(),
            summary: ToolSummary::new(&name, &arguments),
            name,
            arguments,
            output: String::new(),
            is_error: false,
            duration_ms: None,
            expanded: false,
            status: ToolStatus::Running,
            tail: String::new(),
            revision: 0,
            exit_code: None,
            started_at: Some(std::time::Instant::now()),
        }
    }

    pub fn finish(
        &mut self,
        output: String,
        is_error: bool,
        duration_ms: Option<u128>,
        exit_code: Option<i64>,
    ) {
        self.summary
            .finish(&output, is_error, duration_ms, exit_code);
        self.output = output;
        self.is_error = is_error;
        self.duration_ms = duration_ms;
        self.exit_code = exit_code;
        self.status = if is_error {
            ToolStatus::Failed
        } else {
            ToolStatus::Ok
        };
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn detail(&self) -> String {
        if self.status == ToolStatus::Running {
            let elapsed = self
                .started_at
                .map(|started| started.elapsed().as_millis())
                .unwrap_or(0);
            return ToolSummary::running_detail(elapsed);
        }
        self.summary.detail.clone().unwrap_or_default()
    }
}

#[derive(Debug, Clone)]
pub enum ChatItem {
    User(String),
    Assistant(String),
    Tool(usize),
    Info(String),
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolHitbox {
    /// First transcript line of the card (header), inclusive.
    pub start: usize,
    /// First line after the card, exclusive.
    pub end: usize,
    /// Index into the tool log.
    pub tool_index: usize,
}

/// Rendered transcript line range for one `ChatItem`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ItemRange {
    item: usize,
    start: usize,
    end: usize,
}

#[derive(Debug, Clone, Copy)]
struct ReasoningTiming {
    first: Instant,
    last: Instant,
}

#[derive(Debug, Clone)]
pub struct ReplyStats {
    pub duration_ms: u128,
    pub completion_tokens: u64,
    pub estimated: bool,
    pub model: String,
    pub clock: Option<String>,
    pub tools: usize,
    pub files: usize,
}

#[derive(Debug, Clone)]
struct MarkdownCache {
    text: String,
    width: u16,
    mode: ThemeMode,
    theme_name: &'static str,
    lines: Arc<Vec<Line<'static>>>,
}

#[derive(Debug)]
struct TranscriptCache {
    width: u16,
    mode: ThemeMode,
    theme_name: &'static str,
    items: usize,
    lines: Arc<Vec<Line<'static>>>,
    tool_hitboxes: Arc<Vec<ToolHitbox>>,
    item_ranges: Arc<Vec<ItemRange>>,
}

#[derive(Debug, Default)]
pub struct ChatState {
    pub items: Vec<ChatItem>,
    pub streaming: Option<usize>,
    pub scroll: u16,
    pub auto_scroll: bool,
    pub line_count: usize,
    pub viewport_height: u16,
    pub thinking_expanded: bool,
    pub tail_lines: usize,
    pub tool_density: ToolDensity,
    pub code_wrap: bool,
    /// Item index of the focused turn's user prompt, if any.
    pub focus: Option<usize>,
    pending: usize,
    assistant_stats: HashMap<usize, ReplyStats>,
    reasoning: HashMap<usize, String>,
    reasoning_timing: HashMap<usize, ReasoningTiming>,
    markdown_cache: HashMap<usize, MarkdownCache>,
    error_hints: HashMap<usize, String>,
    transcript_cache: Option<TranscriptCache>,
    tool_hitboxes: Arc<Vec<ToolHitbox>>,
    item_ranges: Arc<Vec<ItemRange>>,
    /// Most recent rendered transcript lines, used for incremental search.
    last_lines: Option<Arc<Vec<Line<'static>>>>,
    search_query: String,
    search_lines: Vec<usize>,
    search_active: Option<usize>,
}

impl ChatState {
    pub fn new() -> Self {
        Self {
            auto_scroll: true,
            tail_lines: 3,
            tool_density: ToolDensity::Normal,
            code_wrap: true,
            ..Self::default()
        }
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.streaming = None;
        self.scroll = 0;
        self.auto_scroll = true;
        self.line_count = 0;
        self.assistant_stats.clear();
        self.reasoning.clear();
        self.reasoning_timing.clear();
        self.thinking_expanded = false;
        self.markdown_cache.clear();
        self.error_hints.clear();
        self.transcript_cache = None;
        self.tool_hitboxes = Arc::new(Vec::new());
        self.item_ranges = Arc::new(Vec::new());
        self.focus = None;
        self.last_lines = None;
        self.search_query.clear();
        self.search_lines.clear();
        self.search_active = None;
    }

    pub fn append_reasoning(&mut self, delta: &str) {
        self.transcript_cache = None;
        let index = self.ensure_streaming();
        self.reasoning.entry(index).or_default().push_str(delta);
        let now = Instant::now();
        self.reasoning_timing
            .entry(index)
            .and_modify(|timing| timing.last = now)
            .or_insert(ReasoningTiming {
                first: now,
                last: now,
            });
    }

    /// Set how many output lines a collapsed tool card shows.
    pub fn set_tool_density(&mut self, density: ToolDensity) {
        if self.tool_density != density {
            self.tool_density = density;
            self.transcript_cache = None;
        }
    }

    /// Tool card covering a transcript line, if any.
    pub fn tool_at_line(&self, line: usize) -> Option<usize> {
        self.tool_hitboxes
            .iter()
            .find(|hit| line >= hit.start && line < hit.end)
            .map(|hit| hit.tool_index)
    }

    /// Recorded card line ranges for the current transcript layout.
    pub fn tool_hitboxes(&self) -> &[ToolHitbox] {
        self.tool_hitboxes.as_slice()
    }

    fn turn_range_for(&self, index: usize) -> Option<(usize, usize)> {
        if !matches!(self.items.get(index), Some(ChatItem::User(_))) {
            return None;
        }
        let end = self.items[index + 1..]
            .iter()
            .position(|item| matches!(item, ChatItem::User(_)))
            .map(|offset| index + 1 + offset)
            .unwrap_or(self.items.len());
        Some((index, end))
    }

    /// Item range of the focused turn, `start..end` (end exclusive).
    pub fn focused_turn_range(&self) -> Option<(usize, usize)> {
        self.focus.and_then(|index| self.turn_range_for(index))
    }

    /// Focus the next user prompt, clamping at the last turn.
    pub fn next_turn(&mut self) -> Option<usize> {
        let users: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| matches!(item, ChatItem::User(_)).then_some(index))
            .collect();
        let first = *users.first()?;
        let next = match self.focus {
            Some(current) => users
                .iter()
                .copied()
                .find(|&index| index > current)
                .unwrap_or(current),
            None => first,
        };
        self.focus = Some(next);
        Some(next)
    }

    /// Focus the previous user prompt, clamping at the first turn.
    pub fn prev_turn(&mut self) -> Option<usize> {
        let users: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| matches!(item, ChatItem::User(_)).then_some(index))
            .collect();
        let first = *users.first()?;
        let last = *users.last().unwrap();
        let previous = match self.focus {
            Some(current) => users
                .iter()
                .rev()
                .copied()
                .find(|&index| index < current)
                .unwrap_or(first),
            None => last,
        };
        self.focus = Some(previous);
        Some(previous)
    }

    fn item_range(&self, item: usize) -> Option<ItemRange> {
        self.item_ranges
            .iter()
            .copied()
            .find(|range| range.item == item)
    }

    fn last_line_end(&self) -> usize {
        self.item_ranges
            .last()
            .map(|range| range.end)
            .unwrap_or(self.line_count)
    }

    /// Transcript line range `(start, end)` for a turn, end exclusive.
    pub fn turn_line_range(&self, index: usize) -> Option<(usize, usize)> {
        let (start, end) = self.turn_range_for(index)?;
        let start_line = self.item_range(start)?.start;
        let end_line = if end < self.items.len() {
            self.item_range(end)
                .map(|range| range.start)
                .unwrap_or_else(|| self.last_line_end())
        } else {
            self.last_line_end()
        };
        Some((start_line, end_line))
    }

    /// Turn whose rendered line range contains `line`.
    pub fn turn_at_line(&self, line: usize) -> Option<usize> {
        let users: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| matches!(item, ChatItem::User(_)).then_some(index))
            .collect();
        for (position, &user) in users.iter().enumerate() {
            let Some(range) = self.item_range(user) else {
                continue;
            };
            let end = users
                .get(position + 1)
                .and_then(|&next| self.item_range(next))
                .map(|range| range.start)
                .unwrap_or_else(|| self.last_line_end());
            if line >= range.start && line < end {
                return Some(user);
            }
        }
        None
    }

    /// A turn as Markdown: its user prompt, assistant text, and tool summaries.
    pub fn turn_text(&self, index: usize, tools: &[ToolLogEntry]) -> Option<String> {
        let (start, end) = self.turn_range_for(index)?;
        let mut parts = Vec::new();
        for item in &self.items[start..end] {
            match item {
                ChatItem::User(text) | ChatItem::Assistant(text) => {
                    if !text.trim().is_empty() {
                        parts.push(text.clone());
                    }
                }
                ChatItem::Tool(tool_index) => {
                    if let Some(tool) = tools.get(*tool_index) {
                        parts.push(format!("[{}] {}", tool.name, tool.summary.title));
                    }
                }
                ChatItem::Info(text) => parts.push(format!("· {text}")),
                ChatItem::Error(text) => parts.push(format!("! {text}")),
            }
        }
        Some(parts.join("\n\n"))
    }

    /// Last fenced code block in a turn's assistant text.
    pub fn turn_code_block(&self, index: usize) -> Option<String> {
        let (start, end) = self.turn_range_for(index)?;
        let mut last = None;
        let mut current: Vec<&str> = Vec::new();
        let mut open = false;
        for item in &self.items[start..end] {
            let ChatItem::Assistant(text) = item else {
                continue;
            };
            for line in text.lines() {
                let trimmed = line.trim_start();
                if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                    if open {
                        last = Some(current.join("\n"));
                        current.clear();
                        open = false;
                    } else {
                        current.clear();
                        open = true;
                    }
                } else if open {
                    current.push(line);
                }
            }
        }
        if open && !current.is_empty() {
            last = Some(current.join("\n"));
        }
        last
    }

    /// Scroll so that the whole turn is visible when possible.
    pub fn scroll_turn_into_view(&mut self, index: usize) {
        let Some((start, end)) = self.turn_line_range(index) else {
            return;
        };
        let height = self.viewport_height.max(1) as usize;
        let current = self.scroll as usize;
        let target = if start < current {
            start
        } else if end > current + height {
            end.saturating_sub(height)
        } else {
            current
        };
        let max = self.line_count.saturating_sub(height);
        self.scroll = target.min(max).min(u16::MAX as usize) as u16;
        self.auto_scroll = self.scroll as usize >= max;
    }

    /// Scroll a specific transcript line into view.
    pub fn scroll_to_line(&mut self, line: usize) {
        let height = self.viewport_height.max(1) as usize;
        let current = self.scroll as usize;
        let target = if line < current || line >= current + height {
            line.saturating_sub(height / 3)
        } else {
            current
        };
        let max = self.line_count.saturating_sub(height);
        self.scroll = target.min(max).min(u16::MAX as usize) as u16;
        self.auto_scroll = self.scroll as usize >= max;
    }

    /// Restore a saved scroll position after closing search.
    pub fn restore_scroll(&mut self, scroll: u16, auto_scroll: bool) {
        self.scroll = scroll;
        self.auto_scroll = auto_scroll;
    }

    fn transcript_line_text(line: &Line<'static>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
    }

    fn scan_search(&self, query: &str) -> Vec<(usize, String)> {
        if query.trim().is_empty() {
            return Vec::new();
        }
        let needle = query.to_ascii_lowercase();
        let Some(lines) = &self.last_lines else {
            return Vec::new();
        };
        lines
            .iter()
            .enumerate()
            .filter_map(|(index, line)| {
                let text = Self::transcript_line_text(line);
                text.to_ascii_lowercase()
                    .contains(&needle)
                    .then(|| (index, one_line(&text, 120)))
            })
            .collect()
    }

    /// Recompute matches from the rendered transcript and store line indices.
    pub fn run_search(&mut self, query: &str) -> Vec<(usize, String)> {
        if query != self.search_query {
            self.search_active = None;
            self.search_query = query.to_string();
        }
        let matches = self.scan_search(query);
        self.search_lines = matches.iter().map(|(line, _)| *line).collect();
        if self
            .search_active
            .is_some_and(|index| index >= self.search_lines.len())
        {
            self.search_active = None;
        }
        matches
    }

    pub fn search_highlight(&self) -> &[usize] {
        &self.search_lines
    }

    pub fn search_active_line(&self) -> Option<usize> {
        self.search_active
            .and_then(|index| self.search_lines.get(index).copied())
    }

    pub fn set_search_active(&mut self, index: usize) {
        if index < self.search_lines.len() {
            self.search_active = Some(index);
        }
    }

    pub fn clear_search_highlight(&mut self) {
        self.search_lines.clear();
        self.search_active = None;
    }

    /// Move to the next or previous match, wrapping. Returns the line index.
    pub fn search_step(&mut self, forward: bool) -> Option<usize> {
        if self.search_lines.is_empty() {
            return None;
        }
        let next = match self.search_active {
            None if forward => 0,
            None => self.search_lines.len() - 1,
            Some(index) if forward => (index + 1) % self.search_lines.len(),
            Some(index) => (index + self.search_lines.len() - 1) % self.search_lines.len(),
        };
        self.search_active = Some(next);
        self.search_lines.get(next).copied()
    }

    pub fn reasoning_for(&self, index: usize) -> Option<&str> {
        self.reasoning
            .get(&index)
            .map(String::as_str)
            .filter(|text| !text.trim().is_empty())
    }

    pub fn toggle_thinking(&mut self) {
        self.thinking_expanded = !self.thinking_expanded;
        self.transcript_cache = None;
    }

    pub fn invalidate_transcript(&mut self) {
        self.transcript_cache = None;
    }

    pub fn set_assistant_stats(&mut self, index: usize, stats: ReplyStats) {
        self.transcript_cache = None;
        self.assistant_stats.insert(index, stats);
    }

    pub fn last_assistant_index(&self) -> Option<usize> {
        self.items
            .iter()
            .rposition(|item| matches!(item, ChatItem::Assistant(_)))
    }

    pub fn has_conversation(&self) -> bool {
        self.items.iter().any(|item| {
            matches!(
                item,
                ChatItem::User(_) | ChatItem::Assistant(_) | ChatItem::Tool(_)
            )
        })
    }

    pub fn transcript_text(&self, tools: &[ToolLogEntry]) -> String {
        let mut output = String::new();
        for item in &self.items {
            match item {
                ChatItem::User(text) => output.push_str(&format!("> {text}\n\n")),
                ChatItem::Assistant(text) => output.push_str(&format!("{text}\n\n")),
                ChatItem::Info(text) => output.push_str(&format!("· {text}\n")),
                ChatItem::Error(text) => output.push_str(&format!("! {text}\n")),
                ChatItem::Tool(index) => {
                    if let Some(tool) = tools.get(*index) {
                        output.push_str(&format!(
                            "[tool {}] {}\n{}\n\n",
                            tool.name, tool.arguments, tool.output
                        ));
                    }
                }
            }
        }
        output
    }

    pub fn search(&self, query: &str) -> Vec<String> {
        let needle = query.to_ascii_lowercase();
        self.items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let (label, text) = match item {
                    ChatItem::User(text) => ("user", text),
                    ChatItem::Assistant(text) => ("assistant", text),
                    ChatItem::Info(text) => ("info", text),
                    ChatItem::Error(text) => ("error", text),
                    ChatItem::Tool(_) => return None,
                };
                text.to_ascii_lowercase()
                    .contains(&needle)
                    .then(|| format!("[{index}] {label}: {}", one_line(text, 160)))
            })
            .collect()
    }

    pub fn push_user(&mut self, text: impl Into<String>) {
        self.transcript_cache = None;
        self.items.push(ChatItem::User(text.into()));
        self.auto_scroll = true;
    }

    pub fn push_info(&mut self, text: impl Into<String>) {
        self.transcript_cache = None;
        self.items.push(ChatItem::Info(text.into()));
    }

    pub fn push_error(&mut self, text: impl Into<String>) {
        let text = text.into();
        if self
            .items
            .iter()
            .rev()
            .take(5)
            .any(|item| matches!(item, ChatItem::Error(previous) if *previous == text))
        {
            return;
        }
        let hint = error_hint(&text);
        self.items.push(ChatItem::Error(text));
        let index = self.items.len() - 1;
        if let Some(hint) = hint {
            self.error_hints.insert(index, hint.to_string());
        }
        self.transcript_cache = None;
    }

    pub fn last_error(&self) -> Option<&str> {
        self.items.iter().rev().find_map(|item| match item {
            ChatItem::Error(text) => Some(text.as_str()),
            _ => None,
        })
    }

    pub fn push_tool(&mut self, index: usize) {
        self.transcript_cache = None;
        self.items.push(ChatItem::Tool(index));
    }

    pub fn ensure_streaming(&mut self) -> usize {
        self.transcript_cache = None;
        if let Some(index) = self.streaming {
            return index;
        }
        self.items.push(ChatItem::Assistant(String::new()));
        let index = self.items.len() - 1;
        self.streaming = Some(index);
        index
    }

    pub fn append_delta(&mut self, delta: &str) {
        self.transcript_cache = None;
        let index = self.ensure_streaming();
        if let Some(ChatItem::Assistant(text)) = self.items.get_mut(index) {
            text.push_str(delta);
        }
    }

    pub fn end_streaming(&mut self) {
        self.streaming = None;
        self.transcript_cache = None;
    }

    /// Rebuild a transcript and tool log from persisted provider messages.
    pub fn restore(messages: &[Message]) -> (Self, Vec<ToolLogEntry>) {
        let mut chat = Self::new();
        let mut tools: Vec<ToolLogEntry> = Vec::new();
        let mut call_index: HashMap<String, usize> = HashMap::new();
        let mut pending: HashMap<String, usize> = HashMap::new();

        for message in messages {
            match message.role {
                Role::System => {
                    if let Some(content) = &message.content
                        && content.starts_with("[context summary")
                    {
                        chat.push_info(content);
                    }
                }
                Role::User => {
                    if let Some(content) = &message.content {
                        chat.push_user(content);
                    }
                }
                Role::Assistant => {
                    if let Some(content) = &message.content
                        && !content.trim().is_empty()
                    {
                        chat.items.push(ChatItem::Assistant(content.clone()));
                    }
                    for call in &message.tool_calls {
                        let index = tools.len();
                        tools.push(ToolLogEntry::new(
                            call.id.clone(),
                            call.name.clone(),
                            call.arguments.clone(),
                        ));
                        chat.push_tool(index);
                        call_index.insert(call.id.clone(), index);
                        pending.insert(call.id.clone(), index);
                    }
                }
                Role::Tool => {
                    let Some(content) = &message.content else {
                        continue;
                    };
                    let Some(call_id) = &message.tool_call_id else {
                        continue;
                    };
                    if let Some(index) = call_index.get(call_id).copied() {
                        let is_error = content.starts_with("ERROR:");
                        tools[index].finish(content.clone(), is_error, None, None);
                        pending.remove(call_id);
                    } else {
                        let index = tools.len();
                        let mut entry = ToolLogEntry::new(call_id.clone(), "tool", "");
                        entry.finish(content.clone(), content.starts_with("ERROR:"), None, None);
                        tools.push(entry);
                        chat.push_tool(index);
                    }
                }
            }
        }

        for index in pending.values() {
            if tools[*index].output.is_empty() {
                tools[*index].output =
                    "ERROR: interrupted tool call; state may be partial.".to_string();
                tools[*index].is_error = true;
                tools[*index].status = ToolStatus::Failed;
                let output = tools[*index].output.clone();
                tools[*index].summary.finish(&output, true, None, None);
            }
        }
        chat.streaming = None;
        chat.auto_scroll = true;
        (chat, tools)
    }

    pub fn scroll_by(&mut self, delta: isize) {
        let max = self
            .line_count
            .saturating_sub(self.viewport_height as usize)
            .min(u16::MAX as usize) as isize;
        self.scroll = (self.scroll as isize + delta).clamp(0, max) as u16;
        if self.scroll as isize >= max {
            self.auto_scroll = true;
            self.pending = 0;
        } else {
            self.auto_scroll = false;
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        self.auto_scroll = true;
        self.pending = 0;
    }

    pub fn scroll_to_top(&mut self) {
        self.auto_scroll = false;
        self.scroll = 0;
    }

    pub fn pending_lines(&self) -> usize {
        self.pending
    }

    pub fn build_lines(
        &mut self,
        width: u16,
        tools: &[ToolLogEntry],
        theme: &Theme,
        syntax: &SyntaxEngine,
        math: &MathEngine,
    ) -> Arc<Vec<Line<'static>>> {
        let palette = theme.palette;
        if self.streaming.is_none()
            && let Some(cache) = &self.transcript_cache
            && cache.width == width
            && cache.mode == theme.mode
            && cache.theme_name == theme.name
            && cache.items == self.items.len()
        {
            let lines = Arc::clone(&cache.lines);
            let hitboxes = Arc::clone(&cache.tool_hitboxes);
            let item_ranges = Arc::clone(&cache.item_ranges);
            crate::trace::record_cache(true);
            self.tool_hitboxes = hitboxes;
            self.item_ranges = item_ranges;
            self.last_lines = Some(Arc::clone(&lines));
            self.apply_scroll(lines.len());
            return lines;
        }
        crate::trace::record_cache(false);
        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut tool_hitboxes: Vec<ToolHitbox> = Vec::new();
        let mut item_ranges: Vec<ItemRange> = Vec::new();
        let prompt_prefix = format!("{} ", theme.glyphs.prompt);
        let result_prefix = format!("  {} ", theme.glyphs.result);
        let result_continuation = "     ";
        let newest_reasoning = self.reasoning.keys().copied().max();

        for (index, item) in self.items.iter().enumerate() {
            if !lines.is_empty() {
                lines.push(Line::from(""));
            }
            let item_start = lines.len();

            match item {
                ChatItem::User(text) => {
                    let style = Style::default()
                        .fg(palette.user)
                        .add_modifier(Modifier::BOLD);
                    lines.extend(wrapped(text, width, &prompt_prefix, "  ", style));
                }
                ChatItem::Assistant(text) => {
                    let reasoning = self.reasoning_for(index).map(str::to_string);
                    let thinking_expanded = self.thinking_expanded;
                    if let Some(reasoning) = reasoning {
                        let duration = self
                            .reasoning_timing
                            .get(&index)
                            .map(|timing| timing.last.duration_since(timing.first))
                            .map(|duration| format!(" · {:.1}s", duration.as_secs_f32()))
                            .unwrap_or_default();
                        let source: Vec<&str> = reasoning.lines().collect();
                        let line_count = if source.len() > 1 {
                            format!(" · {} lines", source.len())
                        } else {
                            String::new()
                        };
                        let label = if thinking_expanded {
                            format!("{} Thinking{duration}{line_count}", theme.glyphs.fold_open)
                        } else if newest_reasoning == Some(index) {
                            format!(
                                "{} Thinking{duration}{line_count} (normal mode: z expand)",
                                theme.glyphs.fold_closed
                            )
                        } else {
                            format!(
                                "{} Thinking{duration}{line_count}",
                                theme.glyphs.fold_closed
                            )
                        };
                        lines.push(Line::from(Span::styled(
                            label,
                            theme.dim().add_modifier(Modifier::BOLD | Modifier::ITALIC),
                        )));
                        let limit = if thinking_expanded {
                            source.len()
                        } else {
                            source.len().min(3)
                        };
                        for line in source.iter().take(limit) {
                            lines.extend(wrapped(
                                line,
                                width,
                                "  ",
                                "  ",
                                theme.dim().add_modifier(Modifier::ITALIC),
                            ));
                        }
                        if !thinking_expanded && source.len() > limit {
                            lines.extend(wrapped(
                                &format!("… {} more lines", source.len() - limit),
                                width,
                                "  ",
                                "  ",
                                theme.dim(),
                            ));
                        }
                        lines.push(Line::from(""));
                    }
                    let cached = self.markdown_cache.remove(&index).filter(|cached| {
                        cached.width == width
                            && cached.mode == theme.mode
                            && cached.theme_name == theme.name
                    });
                    let mut item_lines: Arc<Vec<Line<'static>>> = if let Some(cached) = cached {
                        if cached.text == *text {
                            // Cache hit: keep the entry and share its Arc, no deep clone.
                            let lines = Arc::clone(&cached.lines);
                            self.markdown_cache.insert(index, cached);
                            lines
                        } else if text.starts_with(&cached.text)
                            && cached.text.ends_with('\n')
                            && !text[cached.text.len()..].contains("```")
                        {
                            // Append-only streaming: render only the new block.
                            let suffix = &text[cached.text.len()..];
                            let mut lines = (*cached.lines).clone();
                            lines.extend(render_markdown(
                                suffix,
                                width,
                                theme,
                                syntax,
                                math,
                                self.code_wrap,
                            ));
                            let lines = Arc::new(lines);
                            self.markdown_cache.insert(
                                index,
                                MarkdownCache {
                                    text: text.clone(),
                                    width,
                                    mode: theme.mode,
                                    theme_name: theme.name,
                                    lines: Arc::clone(&lines),
                                },
                            );
                            lines
                        } else {
                            let lines = Arc::new(render_markdown(
                                text,
                                width,
                                theme,
                                syntax,
                                math,
                                self.code_wrap,
                            ));
                            self.markdown_cache.insert(
                                index,
                                MarkdownCache {
                                    text: text.clone(),
                                    width,
                                    mode: theme.mode,
                                    theme_name: theme.name,
                                    lines: Arc::clone(&lines),
                                },
                            );
                            lines
                        }
                    } else {
                        let lines = Arc::new(render_markdown(
                            text,
                            width,
                            theme,
                            syntax,
                            math,
                            self.code_wrap,
                        ));
                        self.markdown_cache.insert(
                            index,
                            MarkdownCache {
                                text: text.clone(),
                                width,
                                mode: theme.mode,
                                theme_name: theme.name,
                                lines: Arc::clone(&lines),
                            },
                        );
                        lines
                    };
                    if item_lines.is_empty() {
                        item_lines = Arc::new(vec![Line::from("")]);
                    }
                    if self.streaming == Some(index)
                        && let Some(last) = Arc::make_mut(&mut item_lines).last_mut()
                    {
                        last.spans.push(Span::styled(
                            theme.glyphs.caret,
                            Style::default().fg(palette.accent),
                        ));
                    }
                    lines.extend(item_lines.iter().cloned());
                    if self.streaming != Some(index)
                        && let Some(stats) = self.assistant_stats.get(&index)
                    {
                        let seconds = stats.duration_ms as f64 / 1000.0;
                        let tokens_per_second = stats.completion_tokens as f64 / seconds.max(0.001);
                        let estimate = if stats.estimated { "~" } else { "" };
                        let mut footer = String::new();
                        if let Some(clock) = &stats.clock {
                            footer.push_str(&format!("{clock} · "));
                        }
                        footer.push_str(&format!(
                            "{seconds:.2}s · {estimate}{tokens_per_second:.1} tok/s"
                        ));
                        if stats.tools > 0 {
                            footer.push_str(&format!(" · {} tools", stats.tools));
                        }
                        if stats.files > 0 {
                            footer.push_str(&format!(" · {} files", stats.files));
                        }
                        footer.push_str(&format!(" · {}", stats.model));
                        lines.extend(wrapped(&footer, width, "  ", "  ", theme.faint()));
                    }
                }
                ChatItem::Tool(tool_index) => {
                    let Some(tool) = tools.get(*tool_index) else {
                        continue;
                    };
                    let card_start = lines.len();
                    let (glyph, color) = match tool.status {
                        ToolStatus::Running => (theme.glyphs.running, palette.accent),
                        ToolStatus::Ok => (theme.glyphs.ok, palette.success),
                        ToolStatus::Failed => (theme.glyphs.fail, palette.error),
                    };
                    let detail = tool.detail();
                    let available = width.saturating_sub(2) as usize;
                    let detail_part =
                        if !detail.is_empty() && display_width(&detail) + 2 < available {
                            format!("  {detail}")
                        } else {
                            String::new()
                        };
                    let title_width = available
                        .saturating_sub(display_width(&detail_part) + 2)
                        .max(4);
                    let title = truncate_display(&tool.summary.title, title_width);
                    let padding = available
                        .saturating_sub(2 + display_width(&title) + display_width(&detail_part));
                    let mut header = vec![
                        Span::styled(format!("{glyph} "), Style::default().fg(color)),
                        Span::styled(
                            title,
                            Style::default().fg(palette.fg).add_modifier(Modifier::BOLD),
                        ),
                    ];
                    if !detail_part.is_empty() {
                        header.push(Span::raw(" ".repeat(padding)));
                        header.push(Span::styled(
                            detail_part,
                            Style::default().fg(if tool.status == ToolStatus::Failed {
                                palette.error
                            } else {
                                palette.dim
                            }),
                        ));
                    }
                    lines.push(Line::from(header));

                    if tool.status == ToolStatus::Running {
                        let tail: Vec<&str> =
                            tool.tail.lines().take(self.tail_lines.max(1)).collect();
                        if tail.is_empty() {
                            lines.extend(wrapped(
                                "running…",
                                width,
                                &result_prefix,
                                result_continuation,
                                theme.faint(),
                            ));
                        } else {
                            for (line_index, line) in tail.iter().enumerate() {
                                let prefix = if line_index == 0 {
                                    &result_prefix
                                } else {
                                    result_continuation
                                };
                                lines.extend(wrapped(
                                    line,
                                    width,
                                    prefix,
                                    result_continuation,
                                    theme.faint(),
                                ));
                            }
                        }
                    } else {
                        let output_lines: Vec<&str> = tool.output.lines().collect();
                        let limit = if tool.expanded {
                            output_lines.len().min(200)
                        } else {
                            output_lines.len().min(self.tool_density.collapsed_lines())
                        };
                        let style = if tool.is_error {
                            Style::default().fg(palette.error)
                        } else {
                            theme.faint()
                        };
                        // Expanded, successful output can be syntax highlighted
                        // when the tool implies a language. Collapsed output and
                        // errors keep the historical faint/error styling.
                        let language = if tool.expanded && !tool.is_error {
                            tool_output_language(tool)
                        } else {
                            None
                        };
                        if let Some(path) = language {
                            for (line_index, line) in output_lines.iter().take(limit).enumerate() {
                                let prefix = if line_index == 0 {
                                    result_prefix.as_str()
                                } else {
                                    result_continuation
                                };
                                let highlighted = syntax.highlight_colored(line, &path, theme);
                                lines.extend(wrap_highlighted(
                                    &highlighted,
                                    width,
                                    prefix,
                                    result_continuation,
                                    theme.faint(),
                                ));
                            }
                        } else {
                            for (line_index, line) in output_lines.iter().take(limit).enumerate() {
                                let prefix = if line_index == 0 {
                                    &result_prefix
                                } else {
                                    result_continuation
                                };
                                lines.extend(wrapped(
                                    line,
                                    width,
                                    prefix,
                                    result_continuation,
                                    style,
                                ));
                            }
                        }
                        if tool.is_error {
                            lines.extend(wrapped(
                                &format!("hint: {}", tool_fix_hint(&tool.name)),
                                width,
                                "     ",
                                "     ",
                                theme.faint(),
                            ));
                        }
                        if !tool.expanded && output_lines.len() > limit {
                            lines.extend(wrapped(
                                &format!(
                                    "… {} more lines (normal mode: t inspect)",
                                    output_lines.len() - limit
                                ),
                                width,
                                "     ",
                                "     ",
                                theme.faint(),
                            ));
                        } else if tool.expanded && output_lines.len() > limit {
                            lines.extend(wrapped(
                                &format!(
                                    "… {} more lines (200-line cap)",
                                    output_lines.len() - limit
                                ),
                                width,
                                "     ",
                                "     ",
                                theme.faint(),
                            ));
                        }
                    }
                    tool_hitboxes.push(ToolHitbox {
                        start: card_start,
                        end: lines.len(),
                        tool_index: *tool_index,
                    });
                }
                ChatItem::Info(text) => {
                    lines.extend(wrapped(text, width, "· ", "  ", theme.dim()));
                }
                ChatItem::Error(text) => {
                    let prefix = format!("{} ", theme.glyphs.fail);
                    lines.extend(wrapped(
                        text,
                        width,
                        &prefix,
                        "  ",
                        Style::default().fg(palette.error),
                    ));
                    if let Some(hint) = self.error_hints.get(&index) {
                        lines.extend(wrapped(
                            &format!("{hint}  ·  (normal mode: r retry · y copy)"),
                            width,
                            "  ",
                            "  ",
                            theme.faint(),
                        ));
                    }
                }
            }
            item_ranges.push(ItemRange {
                item: index,
                start: item_start,
                end: lines.len(),
            });
        }

        self.apply_scroll(lines.len());
        crate::trace::record_transcript_lines(lines.len());
        let tool_hitboxes = Arc::new(tool_hitboxes);
        let item_ranges = Arc::new(item_ranges);
        self.tool_hitboxes = Arc::clone(&tool_hitboxes);
        self.item_ranges = Arc::clone(&item_ranges);
        if self.streaming.is_none() {
            let lines = Arc::new(lines);
            self.last_lines = Some(Arc::clone(&lines));
            self.transcript_cache = Some(TranscriptCache {
                width,
                mode: theme.mode,
                theme_name: theme.name,
                items: self.items.len(),
                lines: Arc::clone(&lines),
                tool_hitboxes,
                item_ranges,
            });
            return lines;
        }
        let lines = Arc::new(lines);
        self.last_lines = Some(Arc::clone(&lines));
        lines
    }

    /// Return only the rows visible in a viewport, with a small overscan.
    ///
    /// The full transcript is cached and shared; the per-frame cost is
    /// proportional to the terminal height instead of the transcript size.
    pub fn visible_lines(
        &self,
        lines: &Arc<Vec<Line<'static>>>,
        height: u16,
        overscan: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let start = (self.scroll as usize).min(lines.len());
        let end = (start + height as usize + overscan).min(lines.len());
        let mut visible = lines[start..end].to_vec();
        let focus_line = self
            .focus
            .and_then(|index| self.turn_line_range(index))
            .map(|(line, _)| line);
        let active_line = self.search_active_line();
        for (offset, line) in visible.iter_mut().enumerate() {
            let line_index = start + offset;
            if !self.search_lines.is_empty() && self.search_lines.binary_search(&line_index).is_ok()
            {
                let active = active_line == Some(line_index);
                paint_row(line, theme.palette.search_bg, active);
            } else if focus_line == Some(line_index) {
                paint_row(line, theme.palette.selection_bg, false);
            }
        }
        visible
    }

    fn apply_scroll(&mut self, len: usize) {
        if !self.auto_scroll && len > self.line_count {
            self.pending = self.pending.saturating_add(len - self.line_count);
        }
        self.line_count = len;
        if self.auto_scroll {
            self.scroll = len
                .saturating_sub(self.viewport_height as usize)
                .min(u16::MAX as usize) as u16;
            self.pending = 0;
        } else {
            let max = len
                .saturating_sub(self.viewport_height as usize)
                .min(u16::MAX as usize) as u16;
            self.scroll = self.scroll.min(max);
            if self.scroll == max {
                self.auto_scroll = true;
                self.pending = 0;
            }
        }
    }
}

/// Paint a background token across a row, including all of its spans.
fn paint_row(line: &mut Line<'static>, background: Color, emphasize: bool) {
    let mut style = line.style.bg(background);
    if emphasize {
        style = style.add_modifier(Modifier::BOLD);
    }
    line.style = style;
    for span in &mut line.spans {
        let mut span_style = span.style.bg(background);
        if emphasize {
            span_style = span_style.add_modifier(Modifier::BOLD);
        }
        span.style = span_style;
    }
}

fn tool_fix_hint(name: &str) -> &'static str {
    match name {
        "read_file" => "check the path with glob/list_dir, then retry with offset/limit",
        "edit_file" | "multi_edit" => {
            "re-read the file; old_string must match exactly and be unique"
        }
        "apply_patch" => "use ---/+++ headers and valid @@ hunk ranges; re-read the file first",
        "write_file" => "check the path and parent directory permissions",
        "run_shell" => "check the command, cwd, and exit code; avoid interactive commands",
        "test_runner" => "read the first failing test, fix it, then rerun the narrowest test",
        "grep" | "glob" => "broaden the pattern or path before concluding it is absent",
        _ => "read the error and change the call instead of retrying it unchanged",
    }
}

fn truncate_display(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let ch_width = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + ch_width > width.saturating_sub(1) {
            break;
        }
        out.push(ch);
        used += ch_width;
    }
    out.push('…');
    out
}

fn error_hint(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("429") || lower.contains("rate limit") {
        Some("rate limited — retry in a moment or switch models (m)")
    } else if lower.contains("401")
        || lower.contains("403")
        || lower.contains("api key")
        || lower.contains("unauthorized")
        || lower.contains("authentication")
    {
        Some("check credentials with F2 API key")
    } else if lower.contains("context")
        || lower.contains("token limit")
        || lower.contains("too long")
        || lower.contains("maximum context")
    {
        Some("run /compact to shrink the context")
    } else if lower.contains("permission") || lower.contains("denied") {
        Some("adjust rules in /permissions")
    } else if lower.contains("timed out") || lower.contains("timeout") {
        Some("retry, or raise tools.shell_timeout_secs")
    } else if lower.contains("connection") || lower.contains("dns") || lower.contains("network") {
        Some("check the provider endpoint or network")
    } else {
        None
    }
}

/// Infer a syntax file name for a tool's expanded output.
///
/// `read_file` is highlighted by the read path's extension, shell output as
/// `sh`, and patches as `diff`. Everything else stays plain (faint fallback).
fn tool_output_language(tool: &ToolLogEntry) -> Option<String> {
    match tool.name.as_str() {
        "read_file" => {
            let args: serde_json::Value = serde_json::from_str(&tool.arguments).ok()?;
            let path = args.get("path").and_then(serde_json::Value::as_str)?;
            let has_extension = std::path::Path::new(path).extension().is_some();
            has_extension.then(|| path.to_string())
        }
        "run_shell" | "test_runner" => Some("output.sh".to_string()),
        "apply_patch" => Some("output.diff".to_string()),
        name if name.contains("diff") || name.contains("patch") => Some("output.diff".to_string()),
        _ => None,
    }
}

/// Wrap syntax-highlighted spans to `width`, preserving per-span styles.
fn wrap_highlighted(
    spans: &[(Style, String)],
    width: u16,
    first_prefix: &str,
    continuation_prefix: &str,
    prefix_style: Style,
) -> Vec<Line<'static>> {
    let width = width.max(4) as usize;
    let first_available = width.saturating_sub(display_width(first_prefix)).max(1);
    let continuation_available = width
        .saturating_sub(display_width(continuation_prefix))
        .max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut current_text = String::new();
    let mut current_style: Option<Style> = None;
    let mut used = 0usize;
    let mut available = first_available;
    let mut prefix = first_prefix;

    for (style, text) in spans {
        for ch in text.chars() {
            let ch_width = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if used > 0 && used + ch_width > available {
                if let Some(style) = current_style.take() {
                    current.push(Span::styled(std::mem::take(&mut current_text), style));
                }
                let mut line_spans = vec![Span::styled(prefix.to_string(), prefix_style)];
                line_spans.append(&mut current);
                lines.push(Line::from(line_spans));
                used = 0;
                available = continuation_available;
                prefix = continuation_prefix;
            }
            if current_style != Some(*style) {
                if let Some(style) = current_style {
                    current.push(Span::styled(std::mem::take(&mut current_text), style));
                }
                current_style = Some(*style);
            }
            current_text.push(ch);
            used += ch_width;
        }
    }
    if let Some(style) = current_style {
        current.push(Span::styled(current_text, style));
    }
    if !current.is_empty() || lines.is_empty() {
        let mut line_spans = vec![Span::styled(prefix.to_string(), prefix_style)];
        line_spans.append(&mut current);
        lines.push(Line::from(line_spans));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered_text(lines: &[Line<'_>]) -> String {
        lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.as_ref())
            .collect::<Vec<_>>()
            .join("")
    }

    fn math_engine() -> MathEngine {
        MathEngine::new(crate::config::MathMode::Unicode)
    }

    #[test]
    fn reasoning_is_captured_and_rendered() {
        let theme = Theme::from_name("mono-dark");
        let syntax = SyntaxEngine::new();
        let mut chat = ChatState::new();
        chat.append_reasoning("first thought\nsecond thought\nthird thought\nfourth thought");
        chat.append_delta("final answer");

        let lines = chat.build_lines(80, &[], &theme, &syntax, &math_engine());
        let text = rendered_text(&lines);
        assert!(text.contains("Thinking"));
        assert!(text.contains("first thought"));
        assert!(text.contains("more lines"));
        assert!(text.contains("final answer"));

        chat.toggle_thinking();
        let expanded = rendered_text(&chat.build_lines(80, &[], &theme, &syntax, &math_engine()));
        assert!(expanded.contains("fourth thought"));
        assert!(!expanded.contains("more lines"));
    }

    #[test]
    fn markdown_cache_keeps_sharing_its_arc_on_repeated_builds() {
        let theme = Theme::from_name("mono-dark");
        let syntax = SyntaxEngine::new();
        let mut chat = ChatState::new();
        chat.append_delta("hello **world**");
        let first = chat.build_lines(80, &[], &theme, &syntax, &math_engine());
        assert!(!first.is_empty());
        let cached = Arc::clone(&chat.markdown_cache.get(&0).unwrap().lines);
        let _ = chat.build_lines(80, &[], &theme, &syntax, &math_engine());
        let again = &chat.markdown_cache.get(&0).unwrap().lines;
        assert!(Arc::ptr_eq(&cached, again));
    }

    #[test]
    fn caches_are_keyed_by_theme_identity() {
        let syntax = SyntaxEngine::new();
        let mut chat = ChatState::new();
        chat.append_delta("hello **world**");
        chat.end_streaming();

        let first_theme = Theme::from_name("mono-dark");
        let second_theme = Theme::from_name("tokyo-night");
        assert_eq!(first_theme.mode, second_theme.mode);

        let _ = chat.build_lines(80, &[], &first_theme, &syntax, &math_engine());
        let first_lines = Arc::clone(&chat.markdown_cache.get(&0).unwrap().lines);
        assert_eq!(
            chat.transcript_cache.as_ref().unwrap().theme_name,
            "mono-dark"
        );

        let _ = chat.build_lines(80, &[], &second_theme, &syntax, &math_engine());
        let second_lines = Arc::clone(&chat.markdown_cache.get(&0).unwrap().lines);
        assert!(!Arc::ptr_eq(&first_lines, &second_lines));
        assert_eq!(
            chat.transcript_cache.as_ref().unwrap().theme_name,
            "tokyo-night"
        );
    }

    #[test]
    fn large_transcripts_reuse_the_completed_cache() {
        let theme = Theme::from_name("mono-dark");
        let syntax = SyntaxEngine::new();
        let mut chat = ChatState::new();
        for index in 0..10_000 {
            chat.push_info(format!("line {index}"));
        }
        let first = chat.build_lines(80, &[], &theme, &syntax, &math_engine());
        assert_eq!(first.len(), chat.line_count);
        let cached = chat.build_lines(80, &[], &theme, &syntax, &math_engine());
        assert_eq!(first.len(), cached.len());
        assert!(chat.transcript_cache.is_some());
        let resized = chat.build_lines(40, &[], &theme, &syntax, &math_engine());
        assert_eq!(resized.len(), first.len());
        assert_eq!(chat.transcript_cache.as_ref().unwrap().width, 40);
    }

    #[test]
    fn dedups_consecutive_errors() {
        let mut chat = ChatState::new();
        chat.push_error("boom");
        chat.push_error("boom");
        assert_eq!(chat.items.len(), 1);
    }

    #[test]
    fn streams_into_one_assistant_item() {
        let mut chat = ChatState::new();
        chat.append_delta("hello ");
        chat.append_delta("world");
        chat.end_streaming();
        chat.append_delta("!");
        assert_eq!(chat.items.len(), 2);
        match &chat.items[0] {
            ChatItem::Assistant(text) => assert_eq!(text, "hello world"),
            _ => panic!("expected assistant"),
        }
    }

    #[test]
    fn assistant_footer_has_timing_and_model() {
        let mut chat = ChatState::new();
        chat.push_user("question");
        let index = chat.ensure_streaming();
        chat.append_delta("answer");
        chat.end_streaming();
        chat.set_assistant_stats(
            index,
            ReplyStats {
                duration_ms: 2_000,
                completion_tokens: 100,
                estimated: false,
                model: "ollama/qwen3.5:9b".to_string(),
                clock: None,
                tools: 0,
                files: 0,
            },
        );
        let lines = chat.build_lines(
            60,
            &[],
            &Theme::dark(),
            &SyntaxEngine::new(),
            &math_engine(),
        );
        let text: String = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.as_ref())
            .collect();
        assert!(text.contains("2.00s"));
        assert!(text.contains("50.0 tok/s"));
        assert!(text.contains("ollama/qwen3.5:9b"));
    }

    #[test]
    fn tool_items_reference_the_log() {
        let mut chat = ChatState::new();
        let mut entry = ToolLogEntry::new("1", "read_file", r#"{"path":"a"}"#);
        entry.finish("ok".to_string(), false, Some(3), None);
        let tools = vec![entry];
        chat.push_tool(0);
        let lines = chat.build_lines(
            40,
            &tools,
            &Theme::dark(),
            &SyntaxEngine::new(),
            &math_engine(),
        );
        let text: String = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.as_ref())
            .collect();
        assert!(text.contains("Read(a)"));
        assert!(text.contains("ok"));
    }

    #[test]
    fn tool_density_controls_collapsed_output_lines() {
        let theme = Theme::from_name("mono-dark");
        let syntax = SyntaxEngine::new();
        let mut chat = ChatState::new();
        let mut entry = ToolLogEntry::new("1", "run_shell", r#"{"command":"ls"}"#);
        entry.finish(
            "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9".to_string(),
            false,
            Some(1),
            Some(0),
        );
        let tools = vec![entry];
        chat.push_tool(0);

        for (density, expected) in [
            (ToolDensity::Compact, 1usize),
            (ToolDensity::Normal, 2),
            (ToolDensity::Verbose, 8),
        ] {
            chat.set_tool_density(density);
            let text =
                rendered_text(&chat.build_lines(80, &tools, &theme, &syntax, &math_engine()));
            for line in 1..=expected {
                assert!(
                    text.contains(&format!("l{line}")),
                    "{density:?} should show l{line}: {text}"
                );
            }
            assert!(
                !text.contains(&format!("l{}", expected + 1)),
                "{density:?} should hide l{}: {text}",
                expected + 1
            );
        }
    }

    #[test]
    fn expanded_tool_output_is_syntax_highlighted() {
        let theme = Theme::from_name("mono-dark");
        let syntax = SyntaxEngine::new();
        let mut chat = ChatState::new();
        let mut entry = ToolLogEntry::new("1", "run_shell", r#"{"command":"true"}"#);
        entry.finish(
            "if true; then\n  echo hello\nfi".to_string(),
            false,
            Some(1),
            Some(0),
        );
        let tools = vec![entry];
        chat.push_tool(0);

        let collapsed = chat.build_lines(80, &tools, &theme, &syntax, &math_engine());
        let collapsed_styled = collapsed
            .iter()
            .skip(1)
            .filter(|line| line.spans.len() > 2)
            .count();
        assert_eq!(collapsed_styled, 0, "collapsed output stays unstyled");

        let mut expanded_tool = tools[0].clone();
        expanded_tool.expanded = true;
        chat.invalidate_transcript();
        let expanded = chat.build_lines(80, &[expanded_tool], &theme, &syntax, &math_engine());
        let styled_lines = expanded
            .iter()
            .skip(1)
            .filter(|line| line.spans.len() > 2)
            .count();
        assert!(
            styled_lines >= 2,
            "expected multiple highlighted output lines, got {styled_lines}"
        );
    }

    #[test]
    fn tool_hitboxes_track_card_rows_and_survive_the_cache() {
        let theme = Theme::from_name("mono-dark");
        let syntax = SyntaxEngine::new();
        let mut chat = ChatState::new();
        chat.push_user("question");
        let mut entry = ToolLogEntry::new("1", "run_shell", r#"{"command":"ls"}"#);
        entry.finish("alpha\nbeta".to_string(), false, Some(1), Some(0));
        let tools = vec![entry];
        chat.push_tool(0);
        chat.push_info("after");

        let lines = chat.build_lines(60, &tools, &theme, &syntax, &math_engine());
        let hitboxes = chat.tool_hitboxes().to_vec();
        assert_eq!(hitboxes.len(), 1);
        let hit = hitboxes[0];
        assert!(hit.end > hit.start);
        assert_eq!(chat.tool_at_line(hit.start), Some(0));
        assert_eq!(chat.tool_at_line(hit.start.saturating_sub(1)), None);
        assert_eq!(chat.tool_at_line(hit.end), None);
        let card = rendered_text(&lines[hit.start..hit.end]);
        assert!(card.contains("Bash(ls)"), "{card}");
        assert!(card.contains("alpha"), "{card}");
        assert!(!card.contains("question"), "{card}");

        // A cache hit reuses the recorded ranges.
        let _ = chat.build_lines(60, &tools, &theme, &syntax, &math_engine());
        assert_eq!(chat.tool_hitboxes(), hitboxes.as_slice());
    }

    #[test]
    fn turn_focus_moves_between_prompts_and_clamps_at_the_ends() {
        let mut chat = ChatState::new();
        chat.push_user("first");
        chat.push_info("between");
        chat.push_user("second");
        chat.push_info("between");
        chat.push_user("third");

        assert_eq!(chat.next_turn(), Some(0));
        assert_eq!(chat.next_turn(), Some(2));
        assert_eq!(chat.next_turn(), Some(4));
        assert_eq!(chat.next_turn(), Some(4), "next clamps at the last turn");
        assert_eq!(chat.prev_turn(), Some(2));
        assert_eq!(chat.prev_turn(), Some(0));
        assert_eq!(
            chat.prev_turn(),
            Some(0),
            "previous clamps at the first turn"
        );

        chat.focus = None;
        assert_eq!(
            chat.prev_turn(),
            Some(4),
            "no focus starts at the last turn"
        );
    }

    #[test]
    fn focused_turn_range_covers_the_whole_turn() {
        let mut chat = ChatState::new();
        chat.push_user("first");
        chat.push_info("between");
        chat.push_user("second");
        chat.focus = Some(0);
        assert_eq!(chat.focused_turn_range(), Some((0, 2)));
        chat.focus = Some(2);
        assert_eq!(chat.focused_turn_range(), Some((2, 3)));
        chat.focus = Some(1);
        assert_eq!(chat.focused_turn_range(), None, "info is not a turn head");
    }

    #[test]
    fn turn_text_and_code_block_cover_the_turn() {
        let mut chat = ChatState::new();
        chat.push_user("question");
        chat.append_delta("intro\n\n```rust\nfn main() {}\n```\n\ntext\n\n```py\nprint(1)\n```\n");
        chat.end_streaming();
        let mut entry = ToolLogEntry::new("1", "run_shell", r#"{"command":"ls"}"#);
        entry.finish("ok".to_string(), false, Some(1), Some(0));
        let tools = vec![entry];
        chat.push_tool(0);

        let text = chat.turn_text(0, &tools).unwrap();
        assert!(text.contains("question"), "{text}");
        assert!(text.contains("fn main() {}"), "{text}");
        assert!(text.contains("[run_shell] Bash(ls)"), "{text}");
        assert_eq!(chat.turn_code_block(0).as_deref(), Some("print(1)"));
        assert_eq!(
            chat.turn_text(1, &tools),
            None,
            "assistant is not a turn head"
        );
    }

    #[test]
    fn search_finds_rendered_lines_and_highlights_them() {
        let theme = Theme::from_name("mono-dark");
        let syntax = SyntaxEngine::new();
        let mut chat = ChatState::new();
        chat.push_user("alpha needle");
        chat.append_delta("beta needle");
        chat.end_streaming();
        chat.viewport_height = 60;
        let lines = chat.build_lines(80, &[], &theme, &syntax, &math_engine());

        let matches = chat.run_search("needle");
        assert!(matches.len() >= 2, "{matches:?}");
        assert_eq!(
            chat.search_highlight(),
            matches.iter().map(|(line, _)| *line).collect::<Vec<_>>()
        );
        chat.set_search_active(0);
        let active = chat.search_active_line().unwrap();
        assert_eq!(
            chat.search_step(true),
            matches.get(1).map(|(line, _)| *line)
        );
        assert_eq!(chat.search_step(false), Some(active));

        let visible = chat.visible_lines(&lines, 60, 0, &theme);
        let start = chat.scroll as usize;
        let row = active.saturating_sub(start);
        if row < visible.len() {
            assert_eq!(visible[row].style.bg, Some(theme.palette.search_bg));
        }
    }

    #[test]
    fn turn_at_line_maps_rows_to_the_owning_turn() {
        let theme = Theme::from_name("mono-dark");
        let syntax = SyntaxEngine::new();
        let mut chat = ChatState::new();
        chat.push_user("first");
        chat.push_info("between");
        chat.push_user("second");
        let _ = chat.build_lines(80, &[], &theme, &syntax, &math_engine());
        let (start, end) = chat.turn_line_range(2).unwrap();
        assert_eq!(chat.turn_at_line(start), Some(2));
        assert_eq!(chat.turn_at_line(end), None);
        let (first_start, _) = chat.turn_line_range(0).unwrap();
        assert_eq!(chat.turn_at_line(first_start), Some(0));
    }

    #[test]
    fn thinking_header_shows_elapsed_duration() {
        let mut chat = ChatState::new();
        chat.append_reasoning("first\nsecond\nthird");
        chat.append_delta("answer");
        let lines = chat.build_lines(
            80,
            &[],
            &Theme::from_name("mono-dark"),
            &SyntaxEngine::new(),
            &math_engine(),
        );
        let text = rendered_text(&lines);
        assert!(text.contains("Thinking ·"), "{text}");
        assert!(text.contains(" · 3 lines"), "{text}");
        assert!(text.contains('s'), "{text}");
    }
}
