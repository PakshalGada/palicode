//! Capability profiles: how much tooling a model is given.
//!
//! The harness should not hand a 7B local model the full 30-tool surface. A
//! profile narrows the registry (and tightens read/output limits for local
//! runtimes) while leaving frontier models untouched.
//!
//! The profile is inferred from the provider name. Users can override the
//! inference with `general.model_profile`.

use crate::config::{Config, ModelProfile};
use crate::tools::{LOCAL_MAX_OUTPUT_BYTES, LOCAL_MAX_READ_LINES, ToolContext, ToolRegistry};
use std::path::Path;
use tracing::debug;

/// Providers that are assumed to need the full tool surface.
pub const FRONTIER_PROVIDERS: &[&str] = &[
    "anthropic",
    "claude",
    "openai",
    "opencode",
    "google",
    "gemini",
    "xai",
    "grok",
];

/// Providers that are known to serve small local models.
pub const LOCAL_PROVIDERS: &[&str] = &[
    "ollama",
    "lmstudio",
    "lm-studio",
    "lm_studio",
    "llama.cpp",
    "llamacpp",
    "llama-cpp",
    "llama_cpp",
];

/// Model ids that usually need the compact tool surface even when served by a
/// frontier provider. This is a heuristic; `general.model_profile` overrides it.
pub const CORE_MODEL_MARKERS: &[&str] = &[
    "flash", "mini", "small", "lite", "free", "nano", "haiku", "instant", "-8b", "-7b", "-4b",
    "-3b", "-1.5b", "-0.5b",
];

/// Resolve the effective profile.
///
/// An explicit setting always wins. `Auto` maps known local runtimes to
/// `Local`, small/flash model ids to `Core`, frontier providers to `Full`, and
/// everything else to `Core`.
pub fn resolve_profile(setting: ModelProfile, provider: &str, model: &str) -> ModelProfile {
    if setting != ModelProfile::Auto {
        return setting;
    }
    let provider = provider.trim().to_ascii_lowercase();
    if provider.is_empty() {
        return ModelProfile::Core;
    }
    if LOCAL_PROVIDERS
        .iter()
        .any(|name| provider == *name || provider.starts_with(name))
    {
        return ModelProfile::Local;
    }
    let model = model.trim().to_ascii_lowercase();
    if CORE_MODEL_MARKERS
        .iter()
        .any(|marker| model.contains(marker))
    {
        return ModelProfile::Core;
    }
    if FRONTIER_PROVIDERS
        .iter()
        .any(|name| provider == *name || provider.starts_with(&format!("{name}-")))
    {
        return ModelProfile::Full;
    }
    ModelProfile::Core
}

/// Build the registry for a session, applying the resolved profile.
pub fn registry_for(
    config: &Config,
    cwd: &Path,
    provider: &str,
    model: &str,
) -> (ToolRegistry, ModelProfile) {
    let profile = resolve_profile(config.general.model_profile, provider, model);
    debug!(
        provider = %provider,
        model = %model,
        profile = %profile,
        "resolved capability profile"
    );
    (
        ToolRegistry::for_config_at(config, cwd).for_profile(profile),
        profile,
    )
}

/// Tighten context limits for small models. A lower user-configured limit is
/// kept; this only caps the defaults.
pub fn apply_context_limits(ctx: &mut ToolContext, profile: ModelProfile) {
    let (read_lines, output_bytes) =
        context_limits(profile, ctx.max_read_lines, ctx.max_output_bytes);
    ctx.max_read_lines = read_lines;
    ctx.max_output_bytes = output_bytes;
}

/// Compute the read/output caps for a profile from a base limit.
pub fn context_limits(
    profile: ModelProfile,
    base_read_lines: usize,
    base_output_bytes: usize,
) -> (usize, usize) {
    if profile == ModelProfile::Local {
        (
            base_read_lines.min(LOCAL_MAX_READ_LINES),
            base_output_bytes.min(LOCAL_MAX_OUTPUT_BYTES),
        )
    } else {
        (base_read_lines, base_output_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontier_providers_get_the_full_profile() {
        for provider in [
            "anthropic",
            "openai",
            "opencode",
            "opencode-go",
            "google",
            "xai",
        ] {
            assert_eq!(
                resolve_profile(ModelProfile::Auto, provider, "model"),
                ModelProfile::Full,
                "{provider}"
            );
        }
    }

    #[test]
    fn local_runtimes_get_the_local_profile() {
        for provider in ["ollama", "lmstudio", "lm-studio", "llama.cpp", "llamacpp"] {
            assert_eq!(
                resolve_profile(ModelProfile::Auto, provider, "model"),
                ModelProfile::Local,
                "{provider}"
            );
        }
    }

    #[test]
    fn unknown_providers_get_the_core_profile() {
        for provider in ["openrouter", "deepseek", "mistral", "my-gateway", ""] {
            assert_eq!(
                resolve_profile(ModelProfile::Auto, provider, "model"),
                ModelProfile::Core,
                "{provider}"
            );
        }
    }

    #[test]
    fn small_model_ids_get_the_core_profile_on_frontier_providers() {
        for model in [
            "deepseek-v4.1-flash",
            "gpt-5.2-mini",
            "claude-haiku-5-5",
            "qwen3.5-7b",
            "some-free-model",
        ] {
            assert_eq!(
                resolve_profile(ModelProfile::Auto, "opencode", model),
                ModelProfile::Core,
                "{model}"
            );
        }
    }

    #[test]
    fn explicit_settings_win() {
        assert_eq!(
            resolve_profile(ModelProfile::Full, "ollama", "qwen"),
            ModelProfile::Full
        );
        assert_eq!(
            resolve_profile(ModelProfile::Core, "anthropic", "claude"),
            ModelProfile::Core
        );
        assert_eq!(
            resolve_profile(ModelProfile::Local, "openai", "gpt"),
            ModelProfile::Local
        );
    }
}
