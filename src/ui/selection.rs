//! Mouse-driven text selection over the rendered terminal buffer.
//!
//! Selection coordinates are absolute screen cells. The buffer snapshot keeps
//! one entry per screen column so selection math is independent of wrapping,
//! styling, and Unicode display width.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use unicode_width::UnicodeWidthStr;

/// A linear selection anchored at the cell where the drag started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSelection {
    pub area: Rect,
    anchor: (u16, u16),
    cursor: (u16, u16),
    pub dragged: bool,
}

impl TextSelection {
    pub fn new(area: Rect, x: u16, y: u16) -> Self {
        Self {
            area,
            anchor: (x, y),
            cursor: (x, y),
            dragged: false,
        }
    }

    pub fn extend(&mut self, x: u16, y: u16) {
        self.cursor = (x, y);
        if self.cursor != self.anchor {
            self.dragged = true;
        }
    }

    /// Start/end positions ordered top-left to bottom-right, inclusive.
    fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        if (self.anchor.1, self.anchor.0) <= (self.cursor.1, self.cursor.0) {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    /// Clamp the ordered selection to `area`, returning screen coordinates.
    fn clamped(&self, area: Rect) -> Option<((u16, u16), (u16, u16))> {
        if area.width == 0 || area.height == 0 {
            return None;
        }
        let (start, end) = self.ordered();
        let left = area.left();
        let right = area.right().saturating_sub(1);
        let top = area.top();
        let bottom = area.bottom().saturating_sub(1);
        let start = (start.0.clamp(left, right), start.1.clamp(top, bottom));
        let end = (end.0.clamp(left, right), end.1.clamp(top, bottom));
        if (start.1, start.0) > (end.1, end.0) {
            return None;
        }
        Some((start, end))
    }

    /// Selected text from the last rendered snapshot, one newline per row.
    pub fn text(&self, snapshot: &SelectionSnapshot) -> String {
        let area = self.area.intersection(snapshot.area);
        let Some((start, end)) = self.clamped(area) else {
            return String::new();
        };
        let mut output = String::new();
        for y in start.1..=end.1 {
            let row = &snapshot.rows[(y - snapshot.area.top()) as usize];
            let x0 = if y == start.1 { start.0 } else { area.left() };
            let x1 = if y == end.1 {
                end.0
            } else {
                area.right().saturating_sub(1)
            };
            let mut line = String::new();
            for x in x0..=x1.min(area.right().saturating_sub(1)) {
                line.push_str(&row[(x - snapshot.area.left()) as usize]);
            }
            while line.ends_with(' ') {
                line.pop();
            }
            output.push_str(&line);
            if y != end.1 {
                output.push('\n');
            }
        }
        output.trim_end_matches('\n').to_string()
    }
}

/// Per-column symbols captured from the rendered buffer.
#[derive(Debug, Clone, Default)]
pub struct SelectionSnapshot {
    pub area: Rect,
    /// One row per screen line; wide characters occupy their leading column and
    /// leave the continuation columns empty.
    pub rows: Vec<Vec<String>>,
}

/// Capture the visible cells inside `area`. Later selection updates can then
/// extract text even if the mouse-up lands before the next repaint.
pub fn snapshot(buffer: &Buffer, area: Rect) -> SelectionSnapshot {
    let area = area.intersection(buffer.area);
    if area.width == 0 || area.height == 0 {
        return SelectionSnapshot::default();
    }
    let mut rows = Vec::with_capacity(area.height as usize);
    for y in area.top()..area.bottom() {
        let mut row = vec![String::new(); area.width as usize];
        let mut x = area.left();
        while x < area.right() {
            let symbol = buffer.cell((x, y)).map_or(" ", |cell| cell.symbol());
            let width = UnicodeWidthStr::width(symbol).max(1) as u16;
            row[(x - area.left()) as usize] = symbol.to_string();
            x = x.saturating_add(width).min(area.right());
        }
        rows.push(row);
    }
    SelectionSnapshot { area, rows }
}

/// Apply a highlight to the selected cells without changing their text.
pub fn highlight(selection: &TextSelection, buffer: &mut Buffer, color: Color) {
    let area = selection.area.intersection(buffer.area);
    let Some((start, end)) = selection.clamped(area) else {
        return;
    };
    for y in start.1..=end.1 {
        let x0 = if y == start.1 { start.0 } else { area.left() };
        let x1 = if y == end.1 {
            end.0
        } else {
            area.right().saturating_sub(1)
        };
        for x in x0..=x1.min(area.right().saturating_sub(1)) {
            if let Some(cell) = buffer.cell_mut((x, y)) {
                cell.set_style(Style::default().bg(color));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;

    fn buffer_with(lines: &[&str]) -> Buffer {
        let width = lines.iter().map(|line| line.len()).max().unwrap_or(0) as u16 + 4;
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, lines.len() as u16));
        for (y, line) in lines.iter().enumerate() {
            buffer.set_string(0, y as u16, line, Style::default());
        }
        buffer
    }

    fn text(buffer: &Buffer, area: Rect, anchor: (u16, u16), cursor: (u16, u16)) -> String {
        let mut selection = TextSelection::new(area, anchor.0, anchor.1);
        selection.extend(cursor.0, cursor.1);
        selection.text(&snapshot(buffer, area))
    }

    #[test]
    fn selects_within_one_line() {
        let buffer = buffer_with(&["hello world"]);
        let area = Rect::new(0, 0, 20, 1);
        assert_eq!(text(&buffer, area, (0, 0), (4, 0)), "hello");
    }

    #[test]
    fn selects_backwards_and_across_lines() {
        let buffer = buffer_with(&["hello", "world"]);
        let area = Rect::new(0, 0, 10, 2);
        assert_eq!(text(&buffer, area, (1, 0), (2, 1)), "ello\nwor");
        assert_eq!(text(&buffer, area, (2, 1), (1, 0)), "ello\nwor");
    }

    #[test]
    fn trims_trailing_spaces_and_handles_wide_characters() {
        let buffer = buffer_with(&["你a   "]);
        let area = Rect::new(0, 0, 10, 1);
        assert_eq!(text(&buffer, area, (0, 0), (9, 0)), "你a");
    }

    #[test]
    fn click_without_drag_is_not_a_selection() {
        let mut selection = TextSelection::new(Rect::new(0, 0, 10, 1), 2, 0);
        selection.extend(2, 0);
        assert!(!selection.dragged);
    }

    #[test]
    fn snapshot_skips_wide_character_continuation_cells() {
        let buffer = buffer_with(&["你a"]);
        let snap = snapshot(&buffer, Rect::new(0, 0, 4, 1));
        assert_eq!(snap.rows[0][0], "你");
        assert_eq!(snap.rows[0][1], "");
        assert_eq!(snap.rows[0][2], "a");
    }
}
