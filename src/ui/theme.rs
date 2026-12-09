//! Monochrome chrome + syntect-backed syntax highlighting.
//!
//! UI chrome stays black/white, while Markdown answers use a small set of
//! semantic accents (headings, links, inline code, tables) and real syntax
//! colors inside fenced code blocks.

use ratatui::style::{Color, Modifier, Style};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use syntect::easy::HighlightLines;
use syntect::highlighting::{
    Color as SynColor, FontStyle, ScopeSelectors, StyleModifier, Theme as SynTheme, ThemeItem,
    ThemeSet, ThemeSettings,
};
use syntect::parsing::SyntaxSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThemeMode {
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub bg: Color,
    pub fg: Color,
    pub dim: Color,
    pub faint: Color,
    pub accent: Color,
    pub accent2: Color,
    pub success: Color,
    pub error: Color,
    pub warning: Color,
    /// Diff `+` foreground; may differ from `success` for colorblind safety.
    pub diff_added: Color,
    /// Diff `-` foreground; may differ from `error` for colorblind safety.
    pub diff_removed: Color,
    pub user: Color,
    pub tool: Color,
    pub border: Color,
    pub border_focus: Color,
    pub selection_bg: Color,
    /// Background for transcript search matches.
    pub search_bg: Color,
    pub input_bg: Color,
    pub added_bg: Color,
    pub removed_bg: Color,
    pub word_added_bg: Color,
    pub word_removed_bg: Color,
    pub status_bg: Color,
    /// Mode badge colors (Plan / Build).
    pub mode_plan: Color,
    pub mode_build: Color,
    // Semantic colors used only by rendered Markdown answers.
    pub heading: Color,
    pub link: Color,
    pub inline_code: Color,
    pub inline_code_bg: Color,
    pub quote: Color,
    pub code_border: Color,
    pub code_bg: Color,
    pub table_border: Color,
    pub table_header: Color,
}

/// Semantic glyphs for chrome. These are geometric symbols, not emoji, and
/// every one has an ASCII fallback for terminals without Unicode.
#[derive(Debug, Clone, Copy)]
pub struct Glyphs {
    pub running: &'static str,
    pub ok: &'static str,
    pub fail: &'static str,
    pub pending: &'static str,
    pub prompt: &'static str,
    pub result: &'static str,
    pub fold_closed: &'static str,
    pub fold_open: &'static str,
    pub caret: &'static str,
    pub vertical: &'static str,
    pub horizontal: &'static str,
    pub spinner: &'static [&'static str],
}

pub const UNICODE_SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
pub const ASCII_SPINNER: &[&str] = &["|", "/", "-", "\\"];

impl Glyphs {
    pub const fn unicode() -> Self {
        Self {
            running: "●",
            ok: "✓",
            fail: "✗",
            pending: "○",
            prompt: "›",
            result: "└",
            fold_closed: "▸",
            fold_open: "▾",
            caret: "▌",
            vertical: "│",
            horizontal: "─",
            spinner: UNICODE_SPINNER,
        }
    }

    pub const fn ascii() -> Self {
        Self {
            running: "*",
            ok: "+",
            fail: "x",
            pending: "o",
            prompt: ">",
            result: "\\",
            fold_closed: ">",
            fold_open: "v",
            caret: "|",
            vertical: "|",
            horizontal: "-",
            spinner: ASCII_SPINNER,
        }
    }
}

impl Default for Glyphs {
    fn default() -> Self {
        Self::unicode()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub mode: ThemeMode,
    pub name: &'static str,
    pub palette: Palette,
    pub glyphs: Glyphs,
}

impl Theme {
    pub fn from_name(name: &str) -> Self {
        let key = name.trim().to_ascii_lowercase();
        if key == "auto" {
            let light = std::env::var("COLORFGBG").is_ok_and(|value| {
                value
                    .rsplit(';')
                    .next()
                    .and_then(|background| background.parse::<u8>().ok())
                    .is_some_and(|background| background >= 8)
            });
            return if light { Self::light() } else { Self::dark() };
        }
        match key.as_str() {
            "light" | "mono-light" | "solarized-light" => Self::light(),
            "tokyo-night" | "tokyonight" | "tokyo" => Self::tokyo_night(),
            "catppuccin" | "catppuccin-mocha" | "mocha" => Self::catppuccin(),
            "gruvbox" | "gruvbox-dark" => Self::gruvbox(),
            "dracula" => Self::dracula(),
            "solarized" | "solarized-dark" => Self::solarized_dark(),
            "high-contrast" | "contrast" => Self::high_contrast(),
            "plain" | "mono" | "no-color" => Self::plain(),
            _ if key.contains("light") => Self::light(),
            _ => Self::dark(),
        }
    }

    /// Names accepted by `theme` in config and `palicode theme list`.
    pub fn available() -> &'static [&'static str] {
        &[
            "mono-dark",
            "mono-light",
            "plain",
            "tokyo-night",
            "catppuccin",
            "gruvbox",
            "dracula",
            "solarized-dark",
            "solarized-light",
            "high-contrast",
        ]
    }

    fn dark_variant(name: &'static str, apply: impl FnOnce(&mut Palette)) -> Self {
        let mut theme = Self::dark();
        theme.name = name;
        apply(&mut theme.palette);
        theme
    }

    pub fn tokyo_night() -> Self {
        Self::dark_variant("tokyo-night", |p| {
            p.bg = Color::Rgb(26, 27, 38);
            p.fg = Color::Rgb(192, 202, 245);
            p.dim = Color::Rgb(86, 95, 137);
            p.faint = Color::Rgb(59, 66, 97);
            p.accent = Color::Rgb(122, 162, 247);
            p.accent2 = Color::Rgb(187, 154, 247);
            p.success = Color::Rgb(158, 206, 106);
            p.error = Color::Rgb(247, 118, 142);
            p.warning = Color::Rgb(224, 175, 104);
            p.user = Color::Rgb(192, 202, 245);
            p.tool = Color::Rgb(125, 207, 255);
            p.border = Color::Rgb(59, 66, 97);
            p.border_focus = Color::Rgb(122, 162, 247);
            p.selection_bg = Color::Rgb(40, 52, 87);
            p.input_bg = Color::Rgb(22, 22, 30);
            p.added_bg = Color::Rgb(32, 48, 58);
            p.removed_bg = Color::Rgb(58, 32, 48);
            p.status_bg = Color::Rgb(22, 22, 30);
            p.heading = Color::Rgb(122, 162, 247);
            p.link = Color::Rgb(125, 207, 255);
            p.inline_code = Color::Rgb(224, 175, 104);
            p.inline_code_bg = Color::Rgb(36, 40, 59);
            p.quote = Color::Rgb(115, 122, 162);
            p.code_border = Color::Rgb(59, 66, 97);
            p.code_bg = Color::Rgb(22, 22, 30);
            p.table_border = Color::Rgb(59, 66, 97);
            p.table_header = Color::Rgb(192, 202, 245);
        })
    }

    pub fn catppuccin() -> Self {
        Self::dark_variant("catppuccin", |p| {
            p.bg = Color::Rgb(30, 30, 46);
            p.fg = Color::Rgb(205, 214, 244);
            p.dim = Color::Rgb(127, 132, 156);
            p.faint = Color::Rgb(82, 85, 104);
            p.accent = Color::Rgb(203, 166, 247);
            p.accent2 = Color::Rgb(137, 180, 250);
            p.success = Color::Rgb(166, 227, 161);
            p.error = Color::Rgb(243, 139, 168);
            p.warning = Color::Rgb(249, 226, 175);
            p.user = Color::Rgb(205, 214, 244);
            p.tool = Color::Rgb(148, 226, 213);
            p.border = Color::Rgb(69, 71, 90);
            p.border_focus = Color::Rgb(203, 166, 247);
            p.selection_bg = Color::Rgb(49, 50, 68);
            p.input_bg = Color::Rgb(24, 24, 37);
            p.added_bg = Color::Rgb(36, 52, 45);
            p.removed_bg = Color::Rgb(58, 34, 48);
            p.status_bg = Color::Rgb(24, 24, 37);
            p.heading = Color::Rgb(137, 180, 250);
            p.link = Color::Rgb(137, 220, 235);
            p.inline_code = Color::Rgb(249, 226, 175);
            p.inline_code_bg = Color::Rgb(49, 50, 68);
            p.quote = Color::Rgb(147, 153, 178);
            p.code_border = Color::Rgb(69, 71, 90);
            p.code_bg = Color::Rgb(24, 24, 37);
            p.table_border = Color::Rgb(69, 71, 90);
            p.table_header = Color::Rgb(205, 214, 244);
        })
    }

    pub fn gruvbox() -> Self {
        Self::dark_variant("gruvbox", |p| {
            p.bg = Color::Rgb(40, 40, 40);
            p.fg = Color::Rgb(235, 219, 178);
            p.dim = Color::Rgb(146, 131, 116);
            p.faint = Color::Rgb(96, 87, 78);
            p.accent = Color::Rgb(250, 189, 47);
            p.accent2 = Color::Rgb(131, 165, 152);
            p.success = Color::Rgb(184, 187, 38);
            p.error = Color::Rgb(251, 73, 52);
            p.warning = Color::Rgb(250, 189, 47);
            p.user = Color::Rgb(235, 219, 178);
            p.tool = Color::Rgb(131, 165, 152);
            p.border = Color::Rgb(80, 73, 69);
            p.border_focus = Color::Rgb(250, 189, 47);
            p.selection_bg = Color::Rgb(60, 56, 54);
            p.input_bg = Color::Rgb(29, 32, 33);
            p.added_bg = Color::Rgb(50, 58, 38);
            p.removed_bg = Color::Rgb(68, 42, 38);
            p.status_bg = Color::Rgb(29, 32, 33);
            p.heading = Color::Rgb(131, 165, 152);
            p.link = Color::Rgb(142, 192, 124);
            p.inline_code = Color::Rgb(250, 189, 47);
            p.inline_code_bg = Color::Rgb(60, 56, 54);
            p.quote = Color::Rgb(168, 153, 132);
            p.code_border = Color::Rgb(80, 73, 69);
            p.code_bg = Color::Rgb(29, 32, 33);
            p.table_border = Color::Rgb(80, 73, 69);
            p.table_header = Color::Rgb(235, 219, 178);
        })
    }

    pub fn dracula() -> Self {
        Self::dark_variant("dracula", |p| {
            p.bg = Color::Rgb(40, 42, 54);
            p.fg = Color::Rgb(248, 248, 242);
            p.dim = Color::Rgb(98, 114, 164);
            p.faint = Color::Rgb(68, 71, 90);
            p.accent = Color::Rgb(189, 147, 249);
            p.accent2 = Color::Rgb(255, 121, 198);
            p.success = Color::Rgb(80, 250, 123);
            p.error = Color::Rgb(255, 85, 85);
            p.warning = Color::Rgb(241, 250, 140);
            p.user = Color::Rgb(248, 248, 242);
            p.tool = Color::Rgb(139, 233, 253);
            p.border = Color::Rgb(68, 71, 90);
            p.border_focus = Color::Rgb(189, 147, 249);
            p.selection_bg = Color::Rgb(68, 71, 90);
            p.input_bg = Color::Rgb(33, 34, 44);
            p.added_bg = Color::Rgb(38, 58, 46);
            p.removed_bg = Color::Rgb(62, 38, 46);
            p.status_bg = Color::Rgb(33, 34, 44);
            p.heading = Color::Rgb(139, 233, 253);
            p.link = Color::Rgb(139, 233, 253);
            p.inline_code = Color::Rgb(241, 250, 140);
            p.inline_code_bg = Color::Rgb(68, 71, 90);
            p.quote = Color::Rgb(129, 140, 180);
            p.code_border = Color::Rgb(68, 71, 90);
            p.code_bg = Color::Rgb(33, 34, 44);
            p.table_border = Color::Rgb(68, 71, 90);
            p.table_header = Color::Rgb(248, 248, 242);
        })
    }

    pub fn solarized_dark() -> Self {
        Self::dark_variant("solarized-dark", |p| {
            p.bg = Color::Rgb(0, 43, 54);
            p.fg = Color::Rgb(131, 148, 150);
            p.dim = Color::Rgb(88, 110, 117);
            p.faint = Color::Rgb(38, 78, 88);
            p.accent = Color::Rgb(38, 139, 210);
            p.accent2 = Color::Rgb(42, 161, 152);
            p.success = Color::Rgb(133, 153, 0);
            p.error = Color::Rgb(220, 50, 47);
            p.warning = Color::Rgb(181, 137, 0);
            p.user = Color::Rgb(147, 161, 161);
            p.tool = Color::Rgb(42, 161, 152);
            p.border = Color::Rgb(7, 54, 66);
            p.border_focus = Color::Rgb(38, 139, 210);
            p.selection_bg = Color::Rgb(7, 54, 66);
            p.input_bg = Color::Rgb(0, 43, 54);
            p.added_bg = Color::Rgb(7, 54, 46);
            p.removed_bg = Color::Rgb(54, 43, 43);
            p.status_bg = Color::Rgb(7, 54, 66);
            p.heading = Color::Rgb(38, 139, 210);
            p.link = Color::Rgb(42, 161, 152);
            p.inline_code = Color::Rgb(181, 137, 0);
            p.inline_code_bg = Color::Rgb(7, 54, 66);
            p.quote = Color::Rgb(88, 110, 117);
            p.code_border = Color::Rgb(7, 54, 66);
            p.code_bg = Color::Rgb(0, 43, 54);
            p.table_border = Color::Rgb(7, 54, 66);
            p.table_header = Color::Rgb(147, 161, 161);
        })
    }

    pub fn high_contrast() -> Self {
        Self::dark_variant("high-contrast", |p| {
            p.bg = Color::Rgb(0, 0, 0);
            p.fg = Color::Rgb(255, 255, 255);
            p.dim = Color::Rgb(200, 200, 200);
            p.faint = Color::Rgb(150, 150, 150);
            p.accent = Color::Rgb(255, 255, 0);
            p.accent2 = Color::Rgb(0, 255, 255);
            p.success = Color::Rgb(0, 255, 0);
            p.error = Color::Rgb(255, 80, 80);
            p.warning = Color::Rgb(255, 255, 0);
            p.user = Color::Rgb(255, 255, 255);
            p.tool = Color::Rgb(0, 255, 255);
            p.border = Color::Rgb(255, 255, 255);
            p.border_focus = Color::Rgb(255, 255, 0);
            p.selection_bg = Color::Rgb(0, 80, 120);
            p.input_bg = Color::Rgb(0, 0, 0);
            p.added_bg = Color::Rgb(0, 60, 0);
            p.removed_bg = Color::Rgb(80, 0, 0);
            p.status_bg = Color::Rgb(20, 20, 20);
            p.heading = Color::Rgb(0, 255, 255);
            p.link = Color::Rgb(0, 255, 255);
            p.inline_code = Color::Rgb(255, 255, 0);
            p.inline_code_bg = Color::Rgb(40, 40, 40);
            p.quote = Color::Rgb(220, 220, 220);
            p.code_border = Color::Rgb(255, 255, 255);
            p.code_bg = Color::Rgb(0, 0, 0);
            p.table_border = Color::Rgb(255, 255, 255);
            p.table_header = Color::Rgb(255, 255, 0);
        })
    }

    /// Black background, white/gray chrome, muted Markdown accents.
    pub fn dark() -> Self {
        Self {
            mode: ThemeMode::Dark,
            name: "mono-dark",
            palette: Palette {
                bg: Color::Rgb(0, 0, 0),
                fg: Color::Rgb(245, 245, 245),
                dim: Color::Rgb(135, 135, 135),
                faint: Color::Rgb(75, 75, 75),
                accent: Color::Rgb(255, 255, 255),
                accent2: Color::Rgb(195, 195, 195),
                success: Color::Rgb(235, 235, 235),
                error: Color::Rgb(255, 255, 255),
                warning: Color::Rgb(185, 185, 185),
                diff_added: Color::Rgb(235, 235, 235),
                diff_removed: Color::Rgb(255, 255, 255),
                user: Color::Rgb(255, 255, 255),
                tool: Color::Rgb(185, 185, 185),
                border: Color::Rgb(60, 60, 60),
                border_focus: Color::Rgb(255, 255, 255),
                selection_bg: Color::Rgb(38, 38, 38),
                search_bg: Color::Rgb(58, 58, 58),
                input_bg: Color::Rgb(10, 10, 10),
                added_bg: Color::Rgb(32, 32, 32),
                removed_bg: Color::Rgb(52, 52, 52),
                word_added_bg: Color::Rgb(55, 70, 55),
                word_removed_bg: Color::Rgb(80, 52, 52),
                status_bg: Color::Rgb(16, 16, 16),
                mode_plan: Color::Rgb(122, 162, 247),
                mode_build: Color::Rgb(158, 206, 106),
                heading: Color::Rgb(122, 162, 247),
                link: Color::Rgb(97, 175, 239),
                inline_code: Color::Rgb(229, 192, 123),
                inline_code_bg: Color::Rgb(32, 32, 32),
                quote: Color::Rgb(160, 160, 160),
                code_border: Color::Rgb(75, 75, 75),
                code_bg: Color::Rgb(18, 18, 18),
                table_border: Color::Rgb(90, 90, 90),
                table_header: Color::Rgb(255, 255, 255),
            },
            glyphs: Glyphs::unicode(),
        }
    }

    /// White background, black/gray chrome, darker Markdown accents.
    pub fn light() -> Self {
        Self {
            mode: ThemeMode::Light,
            name: "mono-light",
            palette: Palette {
                bg: Color::Rgb(255, 255, 255),
                fg: Color::Rgb(10, 10, 10),
                dim: Color::Rgb(105, 105, 105),
                faint: Color::Rgb(175, 175, 175),
                accent: Color::Rgb(0, 0, 0),
                accent2: Color::Rgb(65, 65, 65),
                success: Color::Rgb(20, 20, 20),
                error: Color::Rgb(0, 0, 0),
                warning: Color::Rgb(70, 70, 70),
                diff_added: Color::Rgb(20, 20, 20),
                diff_removed: Color::Rgb(0, 0, 0),
                user: Color::Rgb(0, 0, 0),
                tool: Color::Rgb(70, 70, 70),
                border: Color::Rgb(200, 200, 200),
                border_focus: Color::Rgb(0, 0, 0),
                selection_bg: Color::Rgb(228, 228, 228),
                search_bg: Color::Rgb(205, 205, 205),
                input_bg: Color::Rgb(245, 245, 245),
                added_bg: Color::Rgb(232, 232, 232),
                removed_bg: Color::Rgb(210, 210, 210),
                word_added_bg: Color::Rgb(200, 225, 200),
                word_removed_bg: Color::Rgb(235, 205, 205),
                status_bg: Color::Rgb(240, 240, 240),
                mode_plan: Color::Rgb(30, 80, 180),
                mode_build: Color::Rgb(30, 120, 50),
                heading: Color::Rgb(30, 80, 180),
                link: Color::Rgb(0, 90, 180),
                inline_code: Color::Rgb(140, 80, 0),
                inline_code_bg: Color::Rgb(240, 240, 240),
                quote: Color::Rgb(90, 90, 90),
                code_border: Color::Rgb(180, 180, 180),
                code_bg: Color::Rgb(245, 245, 245),
                table_border: Color::Rgb(150, 150, 150),
                table_header: Color::Rgb(0, 0, 0),
            },
            glyphs: Glyphs::unicode(),
        }
    }

    /// Colorless fallback for `NO_COLOR` and `[tui] color = "never"`.
    ///
    /// All semantic hues collapse to the terminal default; hierarchy comes from
    /// bold/dim modifiers and the glyph set. Grayscale is kept only for
    /// secondary text, borders, and selection so the UI remains legible.
    pub fn plain() -> Self {
        let mut theme = Self::dark();
        theme.name = "plain";
        theme.palette = Palette {
            bg: Color::Reset,
            fg: Color::Reset,
            dim: Color::DarkGray,
            faint: Color::DarkGray,
            accent: Color::Reset,
            accent2: Color::Reset,
            success: Color::Reset,
            error: Color::Reset,
            warning: Color::Reset,
            diff_added: Color::Reset,
            diff_removed: Color::Reset,
            user: Color::Reset,
            tool: Color::Reset,
            border: Color::DarkGray,
            border_focus: Color::Reset,
            selection_bg: Color::DarkGray,
            search_bg: Color::DarkGray,
            input_bg: Color::Reset,
            added_bg: Color::Reset,
            removed_bg: Color::Reset,
            word_added_bg: Color::Reset,
            word_removed_bg: Color::Reset,
            status_bg: Color::Reset,
            mode_plan: Color::Reset,
            mode_build: Color::Reset,
            heading: Color::Reset,
            link: Color::Reset,
            inline_code: Color::Reset,
            inline_code_bg: Color::Reset,
            quote: Color::DarkGray,
            code_border: Color::DarkGray,
            code_bg: Color::Reset,
            table_border: Color::DarkGray,
            table_header: Color::Reset,
        };
        theme
    }

    pub fn with_glyphs(mut self, glyphs: Glyphs) -> Self {
        self.glyphs = glyphs;
        self
    }

    /// Swap diff foregrounds for a blue/orange pair that stays distinct for
    /// deuteranopia and protanopia. Grayscale `plain` is left untouched.
    pub fn with_colorblind_diff(mut self) -> Self {
        if self.name != "plain" {
            self.palette.diff_added = Color::Rgb(86, 182, 242);
            self.palette.diff_removed = Color::Rgb(242, 166, 59);
        }
        self
    }

    pub fn toggle(&mut self) {
        let glyphs = self.glyphs;
        if self.name == "plain" {
            return;
        }
        *self = match self.mode {
            ThemeMode::Dark => Self::light(),
            ThemeMode::Light => Self::dark(),
        };
        self.glyphs = glyphs;
    }

    pub fn text(&self) -> Style {
        Style::default().fg(self.palette.fg)
    }

    pub fn dim(&self) -> Style {
        Style::default().fg(self.palette.dim)
    }

    pub fn faint(&self) -> Style {
        Style::default().fg(self.palette.faint)
    }
}

type CacheKey = (String, String, String, bool);
type SyntaxCache = crate::util::lru::Lru<CacheKey, Arc<Vec<(Style, String)>>>;

/// Loads syntect defaults lazily and highlights individual lines.
/// Results are cached per (extension, text, theme, colored) so redraws stay cheap.
pub struct SyntaxEngine {
    set: OnceLock<SyntaxSet>,
    themes: OnceLock<ThemeSet>,
    custom: Mutex<HashMap<String, Arc<syntect::highlighting::Theme>>>,
    cache: Mutex<SyntaxCache>,
}

impl SyntaxEngine {
    pub fn new() -> Self {
        Self {
            set: OnceLock::new(),
            themes: OnceLock::new(),
            custom: Mutex::new(HashMap::new()),
            cache: Mutex::new(crate::util::lru::Lru::new(8_192)),
        }
    }

    fn set(&self) -> &SyntaxSet {
        self.set.get_or_init(SyntaxSet::load_defaults_newlines)
    }

    fn themes(&self) -> &ThemeSet {
        self.themes.get_or_init(ThemeSet::load_defaults)
    }

    fn custom_theme(&self, theme: &Theme) -> Option<Arc<syntect::highlighting::Theme>> {
        let key = format!("{}:{}", theme.name, theme.mode == ThemeMode::Light);
        if let Ok(cache) = self.custom.lock()
            && let Some(theme) = cache.get(&key)
        {
            return Some(theme.clone());
        }
        let loaded = Arc::new(build_theme(theme));
        if let Ok(mut cache) = self.custom.lock() {
            cache.insert(key, loaded.clone());
        }
        Some(loaded)
    }

    /// Grayscale highlighting for diff panes and other chrome.
    pub fn highlight(&self, text: &str, path: &str, mode: ThemeMode) -> Vec<(Style, String)> {
        self.highlight_impl(text, path, mode, false, None)
    }

    /// Palette-matched colors, used inside Markdown code blocks.
    pub fn highlight_colored(&self, text: &str, path: &str, theme: &Theme) -> Vec<(Style, String)> {
        self.highlight_impl(text, path, theme.mode, true, Some(theme))
    }

    fn highlight_impl(
        &self,
        text: &str,
        path: &str,
        mode: ThemeMode,
        colored: bool,
        ui_theme: Option<&Theme>,
    ) -> Vec<(Style, String)> {
        let extension = Path::new(path)
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("")
            .to_string();
        let theme_key = ui_theme.map(|theme| theme.name).unwrap_or("mono");
        let key = (
            extension.clone(),
            text.to_string(),
            theme_key.to_string(),
            colored,
        );
        if let Ok(mut cache) = self.cache.lock()
            && let Some(hit) = cache.get(&key)
        {
            return hit.as_ref().clone();
        }

        let spans = self.highlight_uncached(text, &extension, mode, colored, ui_theme);
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(key, Arc::new(spans.clone()));
        }
        spans
    }

    fn highlight_uncached(
        &self,
        text: &str,
        extension: &str,
        mode: ThemeMode,
        colored: bool,
        ui_theme: Option<&Theme>,
    ) -> Vec<(Style, String)> {
        let fallback = vec![(Style::default(), text.to_string())];
        let custom = if colored {
            ui_theme.and_then(|theme| self.custom_theme(theme))
        } else {
            None
        };
        let theme_name = match mode {
            ThemeMode::Dark => "base16-ocean.dark",
            ThemeMode::Light => "base16-ocean.light",
        };
        let themes = self.themes();
        let default_theme = themes
            .themes
            .get(theme_name)
            .or_else(|| themes.themes.values().next());
        let Some(theme) = custom.as_deref().or(default_theme) else {
            return fallback;
        };

        let set = self.set();
        let syntax = set
            .find_syntax_by_extension(extension)
            .unwrap_or_else(|| set.find_syntax_plain_text());

        let mut highlighter = HighlightLines::new(syntax, theme);
        match highlighter.highlight_line(text, set) {
            Ok(ranges) => {
                let spans: Vec<(Style, String)> = ranges
                    .into_iter()
                    .filter(|(_, text)| !text.is_empty())
                    .map(|(style, text)| {
                        let color = if colored {
                            Color::Rgb(style.foreground.r, style.foreground.g, style.foreground.b)
                        } else {
                            mono_color(style.foreground, mode)
                        };
                        let mut cell = Style::default().fg(color);
                        if style
                            .font_style
                            .contains(syntect::highlighting::FontStyle::BOLD)
                        {
                            cell = cell.add_modifier(Modifier::BOLD);
                        }
                        if style
                            .font_style
                            .contains(syntect::highlighting::FontStyle::ITALIC)
                        {
                            cell = cell.add_modifier(Modifier::ITALIC);
                        }
                        if style
                            .font_style
                            .contains(syntect::highlighting::FontStyle::UNDERLINE)
                        {
                            cell = cell.add_modifier(Modifier::UNDERLINED);
                        }
                        (cell, text.to_string())
                    })
                    .collect();
                if spans.is_empty() { fallback } else { spans }
            }
            Err(_) => fallback,
        }
    }
}

impl Default for SyntaxEngine {
    fn default() -> Self {
        Self::new()
    }
}

fn to_syn_color(color: Color) -> SynColor {
    match color {
        Color::Rgb(r, g, b) => SynColor { r, g, b, a: 255 },
        Color::Indexed(index) => SynColor {
            r: index,
            g: index,
            b: index,
            a: 255,
        },
        _ => SynColor {
            r: 200,
            g: 200,
            b: 200,
            a: 255,
        },
    }
}

fn build_theme(theme: &Theme) -> SynTheme {
    let p = &theme.palette;
    let settings = ThemeSettings {
        foreground: Some(to_syn_color(p.fg)),
        background: Some(to_syn_color(p.code_bg)),
        caret: Some(to_syn_color(p.accent)),
        selection: Some(to_syn_color(p.selection_bg)),
        ..ThemeSettings::default()
    };

    let rules: [(&str, Color, Option<FontStyle>); 13] = [
        ("comment", p.dim, Some(FontStyle::ITALIC)),
        ("string", p.success, None),
        ("constant.numeric", p.warning, None),
        ("constant", p.warning, None),
        ("keyword", p.accent2, Some(FontStyle::BOLD)),
        ("storage", p.accent2, Some(FontStyle::BOLD)),
        ("entity.name.function", p.accent, None),
        ("support.function", p.accent, None),
        ("entity.name.type", p.tool, None),
        ("support.type", p.tool, None),
        ("variable", p.fg, None),
        ("operator", p.dim, None),
        ("invalid", p.error, None),
    ];
    let mut scopes = Vec::new();
    for (scope, color, font_style) in rules {
        if let Ok(scope) = scope.parse::<ScopeSelectors>() {
            scopes.push(ThemeItem {
                scope,
                style: StyleModifier {
                    foreground: Some(to_syn_color(color)),
                    background: None,
                    font_style,
                },
            });
        }
    }
    SynTheme {
        name: Some("palicode".to_string()),
        author: None,
        settings,
        scopes,
    }
}

/// Collapse syntect's colors to white/gray (dark) or black/gray (light).
fn mono_color(color: syntect::highlighting::Color, mode: ThemeMode) -> Color {
    let luminance =
        (0.2126 * color.r as f32 + 0.7152 * color.g as f32 + 0.0722 * color.b as f32) / 255.0;
    let value = match mode {
        ThemeMode::Dark => {
            if luminance > 0.62 {
                245
            } else if luminance > 0.35 {
                185
            } else {
                120
            }
        }
        ThemeMode::Light => {
            if luminance < 0.30 {
                10
            } else if luminance < 0.58 {
                70
            } else {
                120
            }
        }
    };
    Color::Rgb(value, value, value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_is_grayscale() {
        for theme in [Theme::dark(), Theme::light()] {
            for color in [
                theme.palette.bg,
                theme.palette.fg,
                theme.palette.dim,
                theme.palette.accent,
                theme.palette.error,
                theme.palette.success,
                theme.palette.warning,
                theme.palette.user,
                theme.palette.tool,
                theme.palette.selection_bg,
                theme.palette.search_bg,
                theme.palette.added_bg,
                theme.palette.removed_bg,
            ] {
                if let Color::Rgb(r, g, b) = color {
                    assert_eq!(r, g);
                    assert_eq!(g, b);
                }
            }
        }
    }

    #[test]
    fn syntax_highlighting_is_cached_and_monochrome() {
        let engine = SyntaxEngine::new();
        let first = engine.highlight("fn main() {}", "a.rs", ThemeMode::Dark);
        let second = engine.highlight("fn main() {}", "a.rs", ThemeMode::Dark);
        assert_eq!(first.len(), second.len());
        for (style, text) in first {
            assert!(!text.is_empty());
            if let Some(color) = style.fg
                && let Color::Rgb(r, g, b) = color
            {
                assert_eq!(r, g);
                assert_eq!(g, b);
            }
        }
    }

    #[test]
    fn colored_syntax_highlighting_preserves_hue() {
        let engine = SyntaxEngine::new();
        let spans = engine.highlight_colored("fn main() {}", "a.rs", &Theme::tokyo_night());
        assert!(spans.iter().any(|(style, _)| match style.fg {
            Some(Color::Rgb(r, g, b)) => r != g || g != b,
            _ => false,
        }));
    }

    #[test]
    fn from_name_defaults_to_dark() {
        assert_eq!(Theme::from_name("minimal-dark").mode, ThemeMode::Dark);
        assert_eq!(Theme::from_name("mono-light").mode, ThemeMode::Light);
    }

    #[test]
    fn named_themes_are_registered_and_distinct() {
        for name in Theme::available() {
            let theme = Theme::from_name(name);
            assert!(!theme.name.is_empty(), "{name}");
        }
        let dark = Theme::dark();
        let tokyo = Theme::from_name("tokyo-night");
        assert_eq!(tokyo.name, "tokyo-night");
        assert_ne!(tokyo.palette.bg, dark.palette.bg);
        assert_eq!(Theme::from_name("gruvbox").name, "gruvbox");
        assert_eq!(Theme::from_name("high-contrast").name, "high-contrast");
        assert_eq!(Theme::from_name("plain").name, "plain");
        assert_eq!(Theme::from_name("no-color").name, "plain");
    }

    #[test]
    fn plain_theme_has_no_rgb_colors() {
        let theme = Theme::plain();
        for color in [
            theme.palette.bg,
            theme.palette.fg,
            theme.palette.accent,
            theme.palette.success,
            theme.palette.error,
            theme.palette.warning,
            theme.palette.heading,
            theme.palette.link,
            theme.palette.code_bg,
            theme.palette.status_bg,
        ] {
            assert!(
                !matches!(color, Color::Rgb(..)),
                "plain theme leaked RGB: {color:?}"
            );
        }
        assert_eq!(theme.palette.bg, Color::Reset);
        assert_eq!(theme.palette.fg, Color::Reset);
    }

    #[test]
    fn ascii_glyphs_are_ascii_and_unicode_has_no_emoji() {
        let ascii = Glyphs::ascii();
        for glyph in [
            ascii.running,
            ascii.ok,
            ascii.fail,
            ascii.pending,
            ascii.prompt,
            ascii.result,
            ascii.fold_closed,
            ascii.fold_open,
            ascii.caret,
            ascii.vertical,
            ascii.horizontal,
        ] {
            assert!(glyph.is_ascii(), "non-ASCII glyph: {glyph:?}");
        }
        for frame in ascii.spinner {
            assert!(frame.is_ascii(), "non-ASCII spinner frame: {frame:?}");
        }

        let unicode = Glyphs::unicode();
        for glyph in [
            unicode.running,
            unicode.ok,
            unicode.fail,
            unicode.pending,
            unicode.prompt,
            unicode.result,
            unicode.fold_closed,
            unicode.fold_open,
            unicode.caret,
        ] {
            assert!(
                !glyph.chars().any(is_emoji),
                "emoji in chrome glyph: {glyph:?}"
            );
        }
    }

    fn is_emoji(ch: char) -> bool {
        matches!(ch as u32, 0x1F000..=0x1FAFF | 0xFE0F | 0x200D)
    }

    #[test]
    fn toggling_theme_preserves_glyph_set() {
        let mut theme = Theme::dark().with_glyphs(Glyphs::ascii());
        theme.toggle();
        assert_eq!(theme.mode, ThemeMode::Light);
        assert_eq!(theme.glyphs.running, "*");
    }

    #[test]
    fn colorblind_diff_changes_tokens_but_leaves_plain_alone() {
        let theme = Theme::dark().with_colorblind_diff();
        assert_eq!(theme.palette.diff_added, Color::Rgb(86, 182, 242));
        assert_eq!(theme.palette.diff_removed, Color::Rgb(242, 166, 59));
        assert_ne!(theme.palette.diff_added, theme.palette.success);
        assert_ne!(theme.palette.diff_removed, theme.palette.error);

        let plain = Theme::plain().with_colorblind_diff();
        assert_eq!(plain.palette.diff_added, Color::Reset);
        assert_eq!(plain.palette.diff_removed, Color::Reset);
    }
}
