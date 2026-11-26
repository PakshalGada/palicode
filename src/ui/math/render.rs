//! Convert a laid-out math grid to ratatui lines.

use super::ast::Class;
use super::layout::Grid;
use crate::ui::theme::Theme;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

pub fn cell_style(class: Class, theme: &Theme, inline: bool) -> Style {
    let palette = theme.palette;
    match class {
        Class::Var => {
            let color = if inline { palette.accent } else { palette.fg };
            Style::default().fg(color).add_modifier(Modifier::ITALIC)
        }
        Class::Num => Style::default().fg(if inline { palette.accent } else { palette.fg }),
        Class::Op | Class::Punct => Style::default().fg(palette.dim),
        Class::Rel => Style::default().fg(if inline {
            palette.accent
        } else {
            palette.accent2
        }),
        Class::Text => Style::default().fg(if inline { palette.accent } else { palette.fg }),
    }
}

/// One-row inline math. Returns `None` when the expression needs more than one row.
pub fn inline_spans(grid: &Grid, theme: &Theme) -> Option<Vec<Span<'static>>> {
    if grid.height() != 1 {
        return None;
    }
    let row = grid.rows.first()?;
    let mut spans = Vec::new();
    for cell in row {
        if cell.text == " " {
            spans.push(Span::raw(" "));
        } else {
            spans.push(Span::styled(
                cell.text.clone(),
                cell_style(cell.class, theme, true),
            ));
        }
    }
    Some(spans)
}

/// Render a display math block, centered inside `width` terminal cells.
pub fn block_lines(grid: &Grid, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    let width = width as usize;
    let palette = &theme.palette;
    let cell_width = grid.width();
    let left = width.saturating_sub(cell_width) / 2;
    let background = Style::default().bg(palette.code_bg);

    let mut lines = Vec::new();
    for row in &grid.rows {
        let mut spans = Vec::new();
        if left > 0 {
            spans.push(Span::styled(" ".repeat(left), background));
        }
        for cell in row {
            let style = cell_style(cell.class, theme, false).patch(background);
            spans.push(Span::styled(cell.text.clone(), style));
        }
        let used = left
            + row
                .iter()
                .map(|cell| cell.text.chars().count())
                .sum::<usize>();
        if used < width {
            spans.push(Span::styled(" ".repeat(width - used), background));
        }
        lines.push(Line::from(spans));
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(" ".repeat(width), background)));
    }
    lines
}

pub fn linear_line(text: &str, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    let style = Style::default()
        .fg(theme.palette.inline_code)
        .bg(theme.palette.code_bg);
    let available = width.max(1) as usize;
    let mut lines = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        current.push(ch);
        if current.chars().count() >= available {
            lines.push(Line::from(Span::styled(
                std::mem::take(&mut current),
                style,
            )));
        }
    }
    if !current.is_empty() {
        lines.push(Line::from(Span::styled(current, style)));
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(text.to_string(), style)));
    }
    lines
}
