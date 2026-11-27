//! Small, quiet motion effects that never reflow the layout.
//!
//! Terminals animate color and glyphs well and geometry poorly, so every
//! effect here is a style patch applied over already-rendered lines.

use crate::ui::theme::Theme;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use std::f32::consts::TAU;

pub fn lerp_color(from: Color, to: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    match (from, to) {
        (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) => Color::Rgb(
            (r1 as f32 + (r2 as f32 - r1 as f32) * t).round() as u8,
            (g1 as f32 + (g2 as f32 - g1 as f32) * t).round() as u8,
            (b1 as f32 + (b2 as f32 - b1 as f32) * t).round() as u8,
        ),
        _ => {
            if t >= 0.5 {
                to
            } else {
                from
            }
        }
    }
}

/// Decorate the transcript for the current frame.
///
/// `elapsed` is the running turn's age in seconds; it drives the caret pulse
/// and the running-tool glyph. When the turn is idle this is a no-op.
pub fn decorate(lines: &mut [Line<'static>], theme: &Theme, active: bool, elapsed: f32) {
    if !active {
        return;
    }
    let pulse = (elapsed * TAU / 1.2).sin() * 0.5 + 0.5;
    let caret = lerp_color(theme.palette.dim, theme.palette.accent, 0.35 + 0.65 * pulse);
    for line in lines {
        let is_running = line
            .spans
            .iter()
            .any(|span| span.content.contains("running"));
        let starts_with_action = line
            .spans
            .first()
            .is_some_and(|span| span.content.starts_with(theme.glyphs.running));
        for (index, span) in line.spans.iter_mut().enumerate() {
            if span.content.contains(theme.glyphs.caret) {
                span.style = span.style.fg(caret);
            }
            if is_running && starts_with_action {
                if index == 0 {
                    span.style = span.style.fg(caret).add_modifier(Modifier::BOLD);
                } else if !span.content.contains("running") {
                    span.style = span.style.fg(lerp_color(
                        theme.palette.fg,
                        theme.palette.accent,
                        0.15 + 0.25 * pulse,
                    ));
                }
            }
            if is_running && span.content.contains("running") {
                span.style = span.style.fg(caret);
            }
        }
    }
}

/// A pulsing focus style for the composer prompt.
pub fn prompt_style(theme: &Theme, focused: bool, active: bool, elapsed: f32) -> Style {
    let base = if focused {
        Style::default()
            .fg(theme.palette.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        theme.faint()
    };
    if focused && active {
        let pulse = (elapsed * TAU / 1.2).sin() * 0.5 + 0.5;
        base.fg(lerp_color(
            theme.palette.dim,
            theme.palette.accent,
            0.45 + 0.55 * pulse,
        ))
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_lerp_hits_both_ends() {
        let from = Color::Rgb(0, 0, 0);
        let to = Color::Rgb(100, 50, 20);
        assert_eq!(lerp_color(from, to, 0.0), from);
        assert_eq!(lerp_color(from, to, 1.0), to);
        assert_eq!(lerp_color(from, to, 0.5), Color::Rgb(50, 25, 10));
    }

    #[test]
    fn decoration_is_inert_when_inactive() {
        let theme = Theme::dark();
        let mut lines = vec![Line::from("x ▌")];
        let before = lines.clone();
        decorate(&mut lines, &theme, false, 0.3);
        assert_eq!(lines, before);
    }
}
