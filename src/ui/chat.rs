//! Chat transcript state and rendering helpers.

use crate::provider::Message;
use crate::provider::types::Role;
use crate::ui::markdown::render_markdown;
use crate::ui::theme::{SyntaxEngine, Theme, ThemeMode};
use crate::ui::util::wrapped;
use crate::util::text::one_line;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct ToolLogEntry {
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub output: String,
    pub is_error: bool,
    pub duration_ms: Option<u128>,
    pub expanded: bool,
}

#[derive(Debug, Clone)]
pub enum ChatItem {
    User(String),
    Assistant(String),
    Tool(usize),
    Info(String),
    Error(String),
}

#[derive(Debug, Clone)]
pub struct ReplyStats {
    pub duration_ms: u128,
    pub completion_tokens: u64,
    pub estimated: bool,
    pub model: String,
}

#[derive(Debug, Clone)]
struct MarkdownCache {
    text: String,
    width: u16,
    mode: ThemeMode,
    lines: Vec<Line<'static>>,
}

#[derive(Debug)]
struct TranscriptCache {
    width: u16,
    mode: ThemeMode,
    items: usize,
    lines: Vec<Line<'static>>,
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
    assistant_stats: HashMap<usize, ReplyStats>,
    reasoning: HashMap<usize, String>,
    markdown_cache: HashMap<usize, MarkdownCache>,
    transcript_cache: Option<TranscriptCache>,
}

impl ChatState {
    pub fn new() -> Self {
        Self {
            auto_scroll: true,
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
        self.thinking_expanded = false;
        self.markdown_cache.clear();
        self.transcript_cache = None;
    }

    pub fn append_reasoning(&mut self, delta: &str) {
        self.transcript_cache = None;
        let index = self.ensure_streaming();
        self.reasoning.entry(index).or_default().push_str(delta);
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
        self.items.push(ChatItem::Error(text));
        self.transcript_cache = None;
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
                        tools.push(ToolLogEntry {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            arguments: call.arguments.clone(),
                            output: String::new(),
                            is_error: false,
                            duration_ms: None,
                            expanded: false,
                        });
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
                        tools[index].output = content.clone();
                        tools[index].is_error = content.starts_with("ERROR:");
                        pending.remove(call_id);
                    } else {
                        let index = tools.len();
                        tools.push(ToolLogEntry {
                            id: call_id.clone(),
                            name: "tool".to_string(),
                            arguments: String::new(),
                            output: content.clone(),
                            is_error: content.starts_with("ERROR:"),
                            duration_ms: None,
                            expanded: false,
                        });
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
            }
        }
        chat.streaming = None;
        chat.auto_scroll = true;
        (chat, tools)
    }

    pub fn scroll_by(&mut self, delta: isize) {
        self.auto_scroll = false;
        let max = self
            .line_count
            .saturating_sub(self.viewport_height as usize)
            .min(u16::MAX as usize) as isize;
        self.scroll = (self.scroll as isize + delta).clamp(0, max) as u16;
    }

    pub fn scroll_to_bottom(&mut self) {
        self.auto_scroll = true;
    }

    pub fn scroll_to_top(&mut self) {
        self.auto_scroll = false;
        self.scroll = 0;
    }

    pub fn build_lines(
        &mut self,
        width: u16,
        tools: &[ToolLogEntry],
        theme: &Theme,
        syntax: &SyntaxEngine,
    ) -> Vec<Line<'static>> {
        let palette = theme.palette;
        if self.streaming.is_none()
            && let Some(cache) = &self.transcript_cache
            && cache.width == width
            && cache.mode == theme.mode
            && cache.items == self.items.len()
        {
            let lines = cache.lines.clone();
            self.apply_scroll(lines.len());
            return lines;
        }
        let mut lines: Vec<Line<'static>> = Vec::new();

        for (index, item) in self.items.iter().enumerate() {
            if !lines.is_empty() {
                lines.push(Line::from(""));
            }

            match item {
                ChatItem::User(text) => {
                    let style = Style::default()
                        .fg(palette.user)
                        .add_modifier(Modifier::BOLD);
                    lines.extend(wrapped(text, width, "❯ ", "  ", style));
                }
                ChatItem::Assistant(text) => {
                    let reasoning = self.reasoning_for(index).map(str::to_string);
                    let thinking_expanded = self.thinking_expanded;
                    if let Some(reasoning) = reasoning {
                        let label = if thinking_expanded {
                            "▾ Thinking"
                        } else {
                            "▸ Thinking (z to expand)"
                        };
                        lines.push(Line::from(Span::styled(
                            label,
                            theme.dim().add_modifier(Modifier::BOLD | Modifier::ITALIC),
                        )));
                        let source: Vec<&str> = reasoning.lines().collect();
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
                    let cached = self
                        .markdown_cache
                        .get(&index)
                        .filter(|cached| cached.width == width && cached.mode == theme.mode)
                        .cloned();
                    let mut item_lines = if let Some(cached) = cached {
                        if cached.text == *text {
                            cached.lines
                        } else if text.starts_with(&cached.text)
                            && cached.text.ends_with('\n')
                            && !text[cached.text.len()..].contains("```")
                        {
                            // Append-only streaming: render only the new block.
                            let suffix = &text[cached.text.len()..];
                            let mut lines = cached.lines;
                            lines.extend(render_markdown(suffix, width, theme, syntax));
                            self.markdown_cache.insert(
                                index,
                                MarkdownCache {
                                    text: text.clone(),
                                    width,
                                    mode: theme.mode,
                                    lines: lines.clone(),
                                },
                            );
                            lines
                        } else {
                            let lines = render_markdown(text, width, theme, syntax);
                            self.markdown_cache.insert(
                                index,
                                MarkdownCache {
                                    text: text.clone(),
                                    width,
                                    mode: theme.mode,
                                    lines: lines.clone(),
                                },
                            );
                            lines
                        }
                    } else {
                        let lines = render_markdown(text, width, theme, syntax);
                        self.markdown_cache.insert(
                            index,
                            MarkdownCache {
                                text: text.clone(),
                                width,
                                mode: theme.mode,
                                lines: lines.clone(),
                            },
                        );
                        lines
                    };
                    if item_lines.is_empty() {
                        item_lines.push(Line::from(""));
                    }
                    if self.streaming == Some(index)
                        && let Some(last) = item_lines.last_mut()
                    {
                        last.spans
                            .push(Span::styled("▌", Style::default().fg(palette.accent)));
                    }
                    lines.extend(item_lines);
                    if self.streaming != Some(index)
                        && let Some(stats) = self.assistant_stats.get(&index)
                    {
                        let seconds = stats.duration_ms as f64 / 1000.0;
                        let tokens_per_second = stats.completion_tokens as f64 / seconds.max(0.001);
                        let estimate = if stats.estimated { "~" } else { "" };
                        let footer = format!(
                            "  {seconds:.2}s · {estimate}{tokens_per_second:.1} tok/s · {}",
                            stats.model
                        );
                        lines.extend(wrapped(&footer, width, "", "", theme.dim()));
                    }
                }
                ChatItem::Tool(tool_index) => {
                    let Some(tool) = tools.get(*tool_index) else {
                        continue;
                    };
                    let running = tool.output.is_empty();
                    let (icon, color) = if running {
                        ("▸", palette.tool)
                    } else if tool.is_error {
                        ("✗", palette.error)
                    } else {
                        ("✓", palette.success)
                    };
                    let duration = tool
                        .duration_ms
                        .map(|ms| format!(" ({ms} ms)"))
                        .unwrap_or_default();
                    let args = one_line(&tool.arguments, 120);
                    let header = format!("{icon} {}{duration} {args}", tool.name);
                    lines.extend(wrapped(&header, width, "", "", Style::default().fg(color)));

                    if running {
                        lines.extend(wrapped("running…", width, "  ", "  ", theme.dim()));
                    } else {
                        let output_lines: Vec<&str> = tool.output.lines().collect();
                        let limit = if tool.expanded {
                            output_lines.len()
                        } else {
                            output_lines.len().min(4)
                        };
                        let style = if tool.is_error {
                            Style::default().fg(palette.error)
                        } else {
                            theme.dim()
                        };
                        for line in output_lines.iter().take(limit) {
                            lines.extend(wrapped(line, width, "  ", "  ", style));
                        }
                        if !tool.expanded && output_lines.len() > limit {
                            lines.extend(wrapped(
                                &format!(
                                    "… {} more lines (t to inspect)",
                                    output_lines.len() - limit
                                ),
                                width,
                                "  ",
                                "  ",
                                theme.dim(),
                            ));
                        }
                    }
                }
                ChatItem::Info(text) => {
                    lines.extend(wrapped(text, width, "· ", "  ", theme.dim()));
                }
                ChatItem::Error(text) => {
                    lines.extend(wrapped(
                        text,
                        width,
                        "✗ ",
                        "  ",
                        Style::default().fg(palette.error),
                    ));
                }
            }
        }

        self.apply_scroll(lines.len());
        if self.streaming.is_none() {
            self.transcript_cache = Some(TranscriptCache {
                width,
                mode: theme.mode,
                items: self.items.len(),
                lines: lines.clone(),
            });
        }
        lines
    }

    fn apply_scroll(&mut self, len: usize) {
        self.line_count = len;
        if self.auto_scroll {
            self.scroll = len
                .saturating_sub(self.viewport_height as usize)
                .min(u16::MAX as usize) as u16;
        } else {
            let max = len
                .saturating_sub(self.viewport_height as usize)
                .min(u16::MAX as usize) as u16;
            self.scroll = self.scroll.min(max);
        }
    }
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

    #[test]
    fn reasoning_is_captured_and_rendered() {
        let theme = Theme::from_name("mono-dark");
        let syntax = SyntaxEngine::new();
        let mut chat = ChatState::new();
        chat.append_reasoning("first thought\nsecond thought\nthird thought\nfourth thought");
        chat.append_delta("final answer");

        let lines = chat.build_lines(80, &[], &theme, &syntax);
        let text = rendered_text(&lines);
        assert!(text.contains("Thinking"));
        assert!(text.contains("first thought"));
        assert!(text.contains("more lines"));
        assert!(text.contains("final answer"));

        chat.toggle_thinking();
        let expanded = rendered_text(&chat.build_lines(80, &[], &theme, &syntax));
        assert!(expanded.contains("fourth thought"));
        assert!(!expanded.contains("more lines"));
    }

    #[test]
    fn large_transcripts_reuse_the_completed_cache() {
        let theme = Theme::from_name("mono-dark");
        let syntax = SyntaxEngine::new();
        let mut chat = ChatState::new();
        for index in 0..10_000 {
            chat.push_info(format!("line {index}"));
        }
        let first = chat.build_lines(80, &[], &theme, &syntax);
        assert_eq!(first.len(), chat.line_count);
        let cached = chat.build_lines(80, &[], &theme, &syntax);
        assert_eq!(first.len(), cached.len());
        assert!(chat.transcript_cache.is_some());
        let resized = chat.build_lines(40, &[], &theme, &syntax);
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
            },
        );
        let lines = chat.build_lines(60, &[], &Theme::dark(), &SyntaxEngine::new());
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
        let tools = vec![ToolLogEntry {
            id: "1".to_string(),
            name: "read_file".to_string(),
            arguments: "{\"path\":\"a\"}".to_string(),
            output: "ok".to_string(),
            is_error: false,
            duration_ms: Some(3),
            expanded: false,
        }];
        chat.push_tool(0);
        let lines = chat.build_lines(40, &tools, &Theme::dark(), &SyntaxEngine::new());
        let text: String = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.as_ref())
            .collect();
        assert!(text.contains("read_file"));
        assert!(text.contains("ok"));
    }
}
