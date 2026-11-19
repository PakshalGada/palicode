//! Token estimation and context-window accounting.
//!
//! Providers do not all report usage, and the ones that do only report it after
//! a request. Everything here is intentionally an estimate: it is good enough
//! for a context meter and for deciding when to compact, without ever being
//! presented as an exact billable count.

/// Rough token estimate for a piece of text (about four characters per token).
pub fn estimate_tokens(text: &str) -> u64 {
    (text.chars().count() as u64).div_ceil(4).max(1)
}

/// Estimated token count for a JSON value (used for tool schemas/arguments).
pub fn estimate_json_tokens(value: &serde_json::Value) -> u64 {
    estimate_tokens(&value.to_string())
}

/// Context window for a model id. Unknown ids get a conservative default.
///
/// The catalog (`assets/models.json`) matches provider prefixes and date
/// suffixes, so `anthropic/claude-sonnet-4-5-20250929` and `claude-sonnet-4`
/// resolve to the same entry.
pub fn context_window(model: &str) -> u64 {
    crate::model_catalog::context_window(model).unwrap_or(128_000)
}

/// Provider-aware context window.
///
/// A catalog may contain one entry per provider (models.dev does), so pass the
/// active provider when it is known to avoid picking another provider's limit.
pub fn context_window_for(provider: &str, model: &str) -> u64 {
    crate::model_catalog::context_window_for(Some(provider), model).unwrap_or(128_000)
}

/// Catalog value, or a positive explicit override from configuration.
pub fn context_window_with_override(provider: &str, model: &str, override_window: u64) -> u64 {
    if override_window > 0 {
        override_window
    } else {
        context_window_for(provider, model)
    }
}

/// Everything the context meter needs, in estimated tokens.
#[derive(Debug, Clone, Copy, Default)]
pub struct ContextUsage {
    pub window: u64,
    pub system: u64,
    pub memory: u64,
    pub tools: u64,
    pub conversation: u64,
}

impl ContextUsage {
    pub fn total(&self) -> u64 {
        self.system + self.memory + self.tools + self.conversation
    }

    /// Fraction in `0.0..=1.0`.
    pub fn fraction(&self) -> f64 {
        if self.window == 0 {
            return 0.0;
        }
        (self.total() as f64 / self.window as f64).clamp(0.0, 1.0)
    }

    pub fn percent(&self) -> u64 {
        (self.fraction() * 100.0).round() as u64
    }
}

/// A compact text meter, e.g. `42.1k / 128k (33%)`.
pub fn format_meter(usage: &ContextUsage) -> String {
    format!(
        "{} / {} ({}%)",
        format_tokens(usage.total()),
        format_tokens(usage.window),
        usage.percent()
    )
}

pub fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}m", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_about_four_chars_per_token() {
        assert_eq!(estimate_tokens("12345678"), 2);
        assert_eq!(estimate_tokens(""), 1);
    }

    #[test]
    fn knows_common_context_windows() {
        assert_eq!(context_window("anthropic/claude-opus-5-5"), 1_000_000);
        assert_eq!(context_window("deepseek-v4.1-flash"), 1_000_000);
        assert_eq!(context_window("qwen3.5:9b"), 1_000_000);
        assert_eq!(context_window("openai/gpt-4.1"), 1_047_576);
        assert_eq!(context_window("openai/gpt-5"), 400_000);
        assert_eq!(context_window("unknown-model"), 128_000);
        assert_eq!(
            context_window_for("opencode", "longcat-2.5-free"),
            1_000_000
        );
        assert_eq!(
            context_window_for("opencode", "claude-sonnet-5-5"),
            1_000_000
        );
        assert_eq!(context_window_for("opencode", "gpt-5.5"), 1_050_000);
    }

    #[test]
    fn meter_reports_total_and_percent() {
        let usage = ContextUsage {
            window: 100_000,
            system: 1_000,
            memory: 2_000,
            tools: 3_000,
            conversation: 4_000,
        };
        assert_eq!(usage.total(), 10_000);
        assert_eq!(usage.percent(), 10);
        assert!(format_meter(&usage).contains("10%"));
    }
}
