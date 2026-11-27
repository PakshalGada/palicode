//! Shared TUI primitives: text input, wrapping, popups.

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use textwrap::wrap;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone, Default)]
pub struct TextInput {
    chars: Vec<char>,
    cursor: usize,
}

impl TextInput {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_value(value: impl Into<String>) -> Self {
        let chars: Vec<char> = value.into().chars().collect();
        let cursor = chars.len();
        Self { chars, cursor }
    }

    pub fn set(&mut self, value: impl Into<String>) {
        self.chars = value.into().chars().collect();
        self.cursor = self.chars.len();
    }

    pub fn clear(&mut self) {
        self.chars.clear();
        self.cursor = 0;
    }

    /// Overwrite the buffer before dropping it (for secrets like API keys).
    pub fn wipe(&mut self) {
        self.chars.fill('\0');
        self.clear();
    }

    pub fn take(&mut self) -> String {
        let value = self.value();
        self.clear();
        value
    }

    pub fn value(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    pub fn insert(&mut self, ch: char) {
        self.chars.insert(self.cursor, ch);
        self.cursor += 1;
    }

    pub fn insert_newline(&mut self) {
        self.insert('\n');
    }

    pub fn lines(&self) -> Vec<String> {
        self.value().split('\n').map(str::to_string).collect()
    }

    /// (0-based line, column) of the cursor.
    pub fn cursor_position(&self) -> (usize, usize) {
        let mut line = 0usize;
        let mut column = 0usize;
        for ch in self.chars.iter().take(self.cursor) {
            if *ch == '\n' {
                line += 1;
                column = 0;
            } else {
                column += 1;
            }
        }
        (line, column)
    }

    pub fn replace_from(&mut self, start: usize, value: &str) {
        let start = start.min(self.chars.len());
        self.chars.truncate(start);
        self.chars.extend(value.chars());
        self.cursor = self.chars.len();
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.chars.remove(self.cursor);
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.chars.len() {
            self.chars.remove(self.cursor);
        }
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.chars.len());
    }

    pub fn home(&mut self) {
        self.cursor = self.line_start(self.cursor);
    }

    pub fn end(&mut self) {
        self.cursor = self.line_end(self.cursor);
    }

    /// Move one visual/logical line up, preserving the column when possible.
    pub fn move_up(&mut self) {
        let (line, column) = self.cursor_position();
        if line == 0 {
            return;
        }
        let start = self.line_start(self.cursor);
        let previous_end = start.saturating_sub(1);
        let previous_start = self.line_start(previous_end);
        self.cursor = previous_start + column.min(previous_end.saturating_sub(previous_start));
    }

    /// Move one visual/logical line down, preserving the column when possible.
    pub fn move_down(&mut self) {
        let (_, column) = self.cursor_position();
        let end = self.line_end(self.cursor);
        if end >= self.chars.len() {
            return;
        }
        let next_start = end + 1;
        let next_end = self.line_end(next_start);
        self.cursor = next_start + column.min(next_end.saturating_sub(next_start));
    }

    pub fn move_word_left(&mut self) {
        self.cursor = self.word_start_before(self.cursor);
    }

    pub fn move_word_right(&mut self) {
        self.cursor = self.word_end_after(self.cursor);
    }

    pub fn delete_word_back(&mut self) {
        let start = self.word_start_before(self.cursor);
        self.chars.drain(start..self.cursor);
        self.cursor = start;
    }

    pub fn delete_to_start(&mut self) {
        let start = self.line_start(self.cursor);
        self.chars.drain(start..self.cursor);
        self.cursor = start;
    }

    fn line_start(&self, index: usize) -> usize {
        self.chars[..index.min(self.chars.len())]
            .iter()
            .rposition(|ch| *ch == '\n')
            .map(|position| position + 1)
            .unwrap_or(0)
    }

    fn line_end(&self, index: usize) -> usize {
        self.chars[index.min(self.chars.len())..]
            .iter()
            .position(|ch| *ch == '\n')
            .map(|position| index.min(self.chars.len()) + position)
            .unwrap_or(self.chars.len())
    }

    fn word_start_before(&self, index: usize) -> usize {
        let mut position = index.min(self.chars.len());
        while position > 0 && self.chars[position - 1].is_whitespace() {
            position -= 1;
        }
        while position > 0 && !self.chars[position - 1].is_whitespace() {
            position -= 1;
        }
        position
    }

    fn word_end_after(&self, index: usize) -> usize {
        let mut position = index.min(self.chars.len());
        while position < self.chars.len() && !self.chars[position].is_whitespace() {
            position += 1;
        }
        while position < self.chars.len() && self.chars[position].is_whitespace() {
            position += 1;
        }
        position
    }

    /// Visible slice and cursor column for a fixed-width single-line editor.
    pub fn window(&self, max: usize) -> (String, usize) {
        if max == 0 {
            return (String::new(), 0);
        }
        let skip = self.cursor.saturating_sub(max.saturating_sub(1));
        let text: String = self.chars.iter().skip(skip).take(max).collect();
        (text, self.cursor - skip)
    }
}

pub fn popup_rect(area: Rect, percent_x: u16, percent_y: u16) -> Rect {
    if area.width == 0 || area.height == 0 {
        return area;
    }
    let width = ((area.width as u32 * percent_x as u32) / 100).clamp(1, area.width as u32) as u16;
    let height =
        ((area.height as u32 * percent_y as u32) / 100).clamp(1, area.height as u32) as u16;
    Rect::new(
        area.x + (area.width.saturating_sub(width)) / 2,
        area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    )
}

/// Wrap text into styled lines, prefixing the first line separately.
pub fn wrapped(
    text: &str,
    width: u16,
    first_prefix: &str,
    continuation_prefix: &str,
    style: Style,
) -> Vec<Line<'static>> {
    let width = width.max(4) as usize;
    let mut lines = Vec::new();
    for (line_index, source) in text.split('\n').enumerate() {
        let prefix = if line_index == 0 {
            first_prefix
        } else {
            continuation_prefix
        };
        let prefix_width = display_width(prefix);
        let available = width.saturating_sub(prefix_width).max(1);
        let chunks = wrap(source, available);
        if chunks.is_empty() {
            lines.push(Line::from(vec![Span::styled(prefix.to_string(), style)]));
        } else {
            for (chunk_index, chunk) in chunks.iter().enumerate() {
                let current_prefix = if chunk_index == 0 {
                    prefix
                } else {
                    continuation_prefix
                };
                lines.push(Line::from(vec![
                    Span::styled(current_prefix.to_string(), style),
                    Span::styled(chunk.to_string(), style),
                ]));
            }
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(""));
    }
    lines
}

/// Display width of text in terminal cells (CJK and emoji count as two).
pub fn display_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Truncate to a terminal-cell width, appending an ellipsis when shortened.
pub fn truncate_chars(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if display_width(text) <= max {
        return text.to_string();
    }
    let limit = max.saturating_sub(1);
    let mut result = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + width > limit {
            break;
        }
        result.push(ch);
        used += width;
    }
    result.push('…');
    result
}

pub fn slice_chars(text: &str, skip: usize, max: usize) -> String {
    text.chars().skip(skip).take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_input_edits_at_cursor() {
        let mut input = TextInput::with_value("ac");
        input.left();
        input.insert('b');
        assert_eq!(input.value(), "abc");
        input.backspace();
        assert_eq!(input.value(), "ac");
        input.home();
        input.delete();
        assert_eq!(input.value(), "c");
        input.end();
        input.insert('!');
        assert_eq!(input.value(), "c!");
    }

    #[test]
    fn text_input_moves_by_word_and_line() {
        let mut input = TextInput::with_value("alpha beta");
        input.move_word_left();
        assert_eq!(input.cursor_position(), (0, 6));
        input.end();
        input.delete_word_back();
        assert_eq!(input.value(), "alpha ");
        assert_eq!(input.cursor_position(), (0, 6));

        let mut lines = TextInput::with_value("ab\ncdef");
        lines.end();
        lines.move_up();
        assert_eq!(lines.cursor_position(), (0, 2));
        lines.move_down();
        assert_eq!(lines.cursor_position(), (1, 2));
        lines.home();
        assert_eq!(lines.cursor_position(), (1, 0));
        lines.end();
        assert_eq!(lines.cursor_position(), (1, 4));
    }

    #[test]
    fn text_input_deletes_to_line_start() {
        let mut input = TextInput::with_value("one\ntwo");
        input.delete_to_start();
        assert_eq!(input.value(), "one\n");
        assert_eq!(input.cursor_position(), (1, 0));
    }

    #[test]
    fn popup_is_centered_and_clamped() {
        let popup = popup_rect(Rect::new(0, 0, 100, 40), 50, 50);
        assert_eq!(popup.width, 50);
        assert_eq!(popup.height, 20);
        assert_eq!(popup.x, 25);
        assert_eq!(popup.y, 10);
    }

    #[test]
    fn truncation_counts_terminal_cells() {
        let text = "你好世界";
        assert_eq!(display_width(text), 8);
        let truncated = truncate_chars(text, 5);
        assert!(display_width(&truncated) <= 5);
        assert!(truncated.ends_with('…'));
        assert_eq!(truncate_chars("hello", 10), "hello");
        assert_eq!(truncate_chars("hello", 0), "");
    }

    #[test]
    fn wrapping_prefixes_continuation_lines() {
        let lines = wrapped("one two three four five", 12, "> ", "  ", Style::default());
        assert!(lines.len() > 1);
        assert!(lines[0].spans[0].content.starts_with("> "));
        assert_eq!(lines[1].spans[0].content, "  ");
    }
}
