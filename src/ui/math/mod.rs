//! Unicode 2D math renderer for assistant answers.
//!
//! The pipeline is normalize → parse → layout → render. Display math becomes a
//! baseline-aligned grid of terminal cells; inline math stays on one row or
//! degrades to a compact linear form.

pub mod ast;
pub mod layout;
pub mod lexer;
pub mod parser;
pub mod render;
pub mod symbols;

use crate::config::MathMode;
use crate::ui::theme::Theme;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub struct MathEngine {
    mode: MathMode,
    cache: Mutex<HashMap<Key, Arc<Vec<Line<'static>>>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    tex: String,
    width: u16,
    theme: String,
    display: bool,
}

static ASCII_FALLBACK: AtomicBool = AtomicBool::new(false);

impl MathEngine {
    pub fn new(mode: MathMode) -> Self {
        ASCII_FALLBACK.store(
            std::env::var_os("PALICODE_ASCII").is_some(),
            Ordering::Relaxed,
        );
        Self {
            mode,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn enabled(&self) -> bool {
        self.mode == MathMode::Unicode
    }

    /// Render inline math as one row of spans, or a compact linear fallback.
    pub fn render_inline(&self, tex: &str, theme: &Theme) -> Option<Vec<Span<'static>>> {
        if !self.enabled() {
            return None;
        }
        let node = parser::parse(tex);
        if node.is_empty() {
            return None;
        }
        let grid = layout::layout(&node, false);
        if ASCII_FALLBACK.load(Ordering::Relaxed) {
            return Some(linear_spans(&node.to_linear(), theme, true));
        }
        if let Some(spans) = render::inline_spans(&grid, theme) {
            if spans.is_empty() {
                return None;
            }
            // Guard against pathological inline expressions taking over a line.
            let width: usize = spans
                .iter()
                .map(|span| unicode_width::UnicodeWidthStr::width(span.content.as_ref()))
                .sum();
            if width > 120 {
                return Some(linear_spans(&node.to_linear(), theme, true));
            }
            return Some(spans);
        }
        Some(linear_spans(&node.to_linear(), theme, true))
    }

    pub fn render_block(&self, tex: &str, width: u16, theme: &Theme) -> Vec<Line<'static>> {
        if !self.enabled() {
            return render::linear_line(tex, width, theme);
        }
        let key = Key {
            tex: tex.to_string(),
            width,
            theme: theme.name.to_string(),
            display: true,
        };
        if let Ok(cache) = self.cache.lock()
            && let Some(hit) = cache.get(&key)
        {
            return hit.as_ref().clone();
        }
        let node = parser::parse(tex);
        let grid = layout::layout(&node, true);
        let available = width.saturating_sub(2) as usize;
        let lines = if ASCII_FALLBACK.load(Ordering::Relaxed) || grid.width() > available {
            render::linear_line(&node.to_linear(), width, theme)
        } else {
            render::block_lines(&grid, width, theme)
        };
        if let Ok(mut cache) = self.cache.lock() {
            if cache.len() > 2048 {
                cache.clear();
            }
            cache.insert(key, Arc::new(lines.clone()));
        }
        lines
    }
}

fn linear_spans(text: &str, theme: &Theme, inline: bool) -> Vec<Span<'static>> {
    let style = if inline {
        Style::default().fg(theme.palette.inline_code)
    } else {
        Style::default().fg(theme.palette.fg)
    };
    vec![Span::styled(text.to_string(), style)]
}

/// Rewrite `\(...\)` / `\[...\]` delimiters into the `$` forms that
/// pulldown-cmark understands, without touching code fences or inline code.
pub fn normalize(input: &str) -> String {
    if !input.contains("\\(") && !input.contains("\\[") {
        return input.to_string();
    }
    let mut output = String::with_capacity(input.len());
    let mut fence: Option<(char, usize)> = None;
    for line in input.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if let Some((marker, count)) = fence {
            output.push_str(line);
            let closing: String = std::iter::repeat_n(marker, count).collect();
            if trimmed.starts_with(&closing) {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let marker = trimmed.chars().next().unwrap_or('`');
            let count = trimmed.chars().take_while(|ch| *ch == marker).count();
            fence = Some((marker, count));
            output.push_str(line);
            continue;
        }
        output.push_str(&rewrite_line(line));
    }
    output
}

fn rewrite_line(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut output = String::with_capacity(line.len());
    let mut index = 0usize;
    let mut in_code = false;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '`' {
            in_code = !in_code;
            output.push(ch);
            index += 1;
            continue;
        }
        if !in_code && ch == '\\' && index + 1 < chars.len() {
            match chars[index + 1] {
                '(' | ')' => {
                    output.push('$');
                    index += 2;
                    continue;
                }
                '[' | ']' => {
                    output.push_str("$$");
                    index += 2;
                    continue;
                }
                _ => {}
            }
        }
        output.push(ch);
        index += 1;
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::theme::Theme;

    #[test]
    fn normalizes_escaped_delimiters_outside_code() {
        let input = "inline \\(x^2\\) and block \\[a+b\\]\n```\n\\(keep\\)\n```\nand `\\(code\\)`";
        let output = normalize(input);
        assert!(output.contains("$x^2$"));
        assert!(output.contains("$$a+b$$"));
        assert!(output.contains("\\(keep\\)"));
        assert!(output.contains("`\\(code\\)`"));
    }

    #[test]
    fn renders_display_math_with_multiple_rows() {
        let engine = MathEngine::new(MathMode::Unicode);
        let theme = Theme::dark();
        let lines = engine.render_block(r"\frac{a}{b}", 40, &theme);
        assert!(lines.len() >= 3);
        let text: String = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.as_ref())
            .collect();
        assert!(text.contains('─'));
    }

    #[test]
    fn raw_mode_does_not_rewrite_to_math() {
        let engine = MathEngine::new(MathMode::Raw);
        let theme = Theme::dark();
        assert!(engine.render_inline(r"\frac{a}{b}", &theme).is_none());
        let lines = engine.render_block(r"\frac{a}{b}", 20, &theme);
        let text: String = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.as_ref())
            .collect();
        assert!(text.contains("frac"));
    }
}
