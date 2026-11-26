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

/// Approximate characters per token for a provider/model family.
///
/// Local SentencePiece tokenizers produce fewer characters per token than the
/// OpenAI/Anthropic BPE families, which matters most for compaction decisions.
pub fn chars_per_token(provider: &str, model: &str) -> f64 {
    let provider = provider.to_ascii_lowercase();
    let model = model.to_ascii_lowercase();
    let local = provider.contains("ollama")
        || provider.contains("lmstudio")
        || provider.contains("llama")
        || ["qwen", "llama", "mistral", "gemma", "phi", "deepseek"]
            .iter()
            .any(|family| model.contains(family));
    if local {
        3.4
    } else if model.contains("claude") || model.contains("anthropic") {
        3.8
    } else {
        4.0
    }
}

/// Model-aware estimate. Non-ASCII text (CJK, emoji) is token-dense, so the
/// effective ratio is lowered when it makes up a meaningful share.
pub fn estimate_tokens_for(provider: &str, model: &str, text: &str) -> u64 {
    let chars = text.chars().count();
    if chars == 0 {
        return 1;
    }
    let non_ascii = text.chars().filter(|ch| !ch.is_ascii()).count();
    let density = non_ascii as f64 / chars as f64;
    let ratio = if density > 0.20 {
        1.7
    } else {
        chars_per_token(provider, model)
    };
    ((chars as f64 / ratio).ceil() as u64).max(1)
}

/// Model-aware estimate for stored history, cached by a content hash.
pub fn estimate_message_tokens(provider: &str, model: &str, content: &str) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::sync::{Mutex, OnceLock};

    const CACHE_LIMIT: usize = 4_096;
    static CACHE: OnceLock<Mutex<std::collections::HashMap<u64, u64>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut hasher = DefaultHasher::new();
    provider.hash(&mut hasher);
    model.hash(&mut hasher);
    content.hash(&mut hasher);
    let key = hasher.finish();
    if let Ok(mut cache) = cache.lock() {
        if let Some(tokens) = cache.get(&key) {
            return *tokens;
        }
        let tokens = estimate_tokens_for(provider, model, content);
        if cache.len() >= CACHE_LIMIT {
            cache.clear();
        }
        cache.insert(key, tokens);
        return tokens;
    }
    estimate_tokens_for(provider, model, content)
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
    fn local_tokenizers_are_denser() {
        let text = "a".repeat(340);
        assert!(estimate_tokens_for("ollama", "qwen3.5:9b", &text) >= 100);
        assert!(
            estimate_tokens_for("ollama", "qwen3.5:9b", &text)
                > estimate_tokens_for("openai", "gpt-4.1", &text)
        );
    }

    #[test]
    fn cjk_text_is_token_dense() {
        let cjk = "你好世界".repeat(50);
        let ascii = "hello world ".repeat(10);
        assert!(
            estimate_tokens_for("openai", "gpt-4.1", &cjk)
                > estimate_tokens_for("openai", "gpt-4.1", &ascii)
        );
    }

    #[test]
    fn message_estimates_are_cached_and_stable() {
        let text = "fn main() { println!(\"hello\"); }";
        let first = estimate_message_tokens("ollama", "qwen3.5:9b", text);
        let second = estimate_message_tokens("ollama", "qwen3.5:9b", text);
        assert_eq!(first, second);
        assert_eq!(first, estimate_tokens_for("ollama", "qwen3.5:9b", text));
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
