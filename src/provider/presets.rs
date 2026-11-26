//! Built-in provider presets.
//!
//! These let `palicode --provider xai` work after `palicode auth set xai`
//! without requiring the user to hand-write a `[[providers.list]]` block.
//! A matching user-configured provider always wins over the preset.

use crate::config::ProviderConfig;
use crate::oauth::OAuthEndpoints;

#[derive(Debug, Clone, Copy)]
pub struct OAuthPreset {
    pub authorize_url: Option<&'static str>,
    pub device_authorization_url: Option<&'static str>,
    pub token_url: &'static str,
    pub client_id: &'static str,
    pub client_secret: Option<&'static str>,
    pub scopes: &'static [&'static str],
    pub extra_authorize_params: &'static [(&'static str, &'static str)],
    pub redirect_uri: Option<&'static str>,
    pub callback_port: Option<u16>,
    /// Environment variable that can supply a client id when the preset does
    /// not ship a public one.
    pub client_id_env: &'static str,
}

impl OAuthPreset {
    /// Build runtime endpoints, honoring an environment override for the client
    /// id. Returns `None` when no client id is available.
    pub fn endpoints(self) -> Option<OAuthEndpoints> {
        let client_id = if self.client_id.trim().is_empty() {
            std::env::var(self.client_id_env)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())?
        } else {
            self.client_id.to_string()
        };
        Some(OAuthEndpoints {
            client_id,
            client_secret: self.client_secret.map(str::to_string),
            authorize_url: self.authorize_url.map(str::to_string),
            device_authorization_url: self.device_authorization_url.map(str::to_string),
            token_url: self.token_url.to_string(),
            scopes: self.scopes.iter().map(|scope| scope.to_string()).collect(),
            extra_authorize_params: self
                .extra_authorize_params
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            redirect_uri: self.redirect_uri.map(str::to_string),
            callback_port: self.callback_port,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Preset {
    pub name: &'static str,
    pub base_url: &'static str,
    pub api_key_env: &'static str,
    pub default_model: &'static str,
    pub models_url: Option<&'static str>,
    pub kind: &'static str,
    pub stream_usage: bool,
    /// Local runtimes work without an API key.
    pub local: bool,
    /// Browser/device OAuth metadata, when the provider publishes a client.
    pub oauth: Option<OAuthPreset>,
}

impl Preset {
    pub fn to_config(self) -> ProviderConfig {
        ProviderConfig {
            name: self.name.to_string(),
            kind: self.kind.to_string(),
            base_url: self.base_url.to_string(),
            api_key_env: self.api_key_env.to_string(),
            default_model: self.default_model.to_string(),
            models_url: self.models_url.map(str::to_string),
            stream_usage: self.stream_usage,
            ..ProviderConfig::default()
        }
    }

    /// Short credential hint used by `palicode models`.
    pub fn credential_hint(self) -> String {
        if self.local || self.api_key_env.is_empty() {
            "no key required".to_string()
        } else {
            format!("set ${}", self.api_key_env)
        }
    }
}

/// Presets that speak an OpenAI-compatible chat-completions API.
///
/// `google` uses Gemini's OpenAI-compatible endpoint. Native Gemini, Bedrock,
/// Vertex, and Copilot OAuth need dedicated clients and are intentionally not
/// listed yet.
pub const PRESETS: &[Preset] = &[
    Preset {
        name: "anthropic",
        base_url: "https://api.anthropic.com",
        api_key_env: "ANTHROPIC_API_KEY",
        default_model: "claude-sonnet-4-5",
        models_url: None,
        kind: "anthropic",
        stream_usage: false,
        local: false,
        oauth: None,
    },
    Preset {
        name: "openai",
        base_url: "https://api.openai.com/v1",
        api_key_env: "OPENAI_API_KEY",
        default_model: "gpt-5.2",
        models_url: None,
        kind: "openai_compatible",
        stream_usage: true,
        local: false,
        oauth: None,
    },
    Preset {
        name: "opencode-go",
        base_url: "https://opencode.ai/inference/go/openai/v1",
        api_key_env: "OPENCODE_API_KEY",
        default_model: "deepseek-v4.1-flash",
        models_url: Some("https://opencode.ai/inference/go/v1/models"),
        kind: "openai_compatible",
        stream_usage: true,
        local: false,
        oauth: None,
    },
    Preset {
        name: "xai",
        base_url: "https://api.x.ai/v1",
        api_key_env: "XAI_API_KEY",
        default_model: "grok-4.7",
        models_url: None,
        kind: "openai_compatible",
        stream_usage: true,
        local: false,
        oauth: Some(OAuthPreset {
            authorize_url: Some("https://auth.x.ai/oauth2/authorize"),
            device_authorization_url: Some("https://auth.x.ai/oauth2/device/code"),
            token_url: "https://auth.x.ai/oauth2/token",
            client_id: "b1a00492-073a-47ea-816f-4c329264a828",
            client_secret: None,
            scopes: &[
                "openid",
                "profile",
                "email",
                "offline_access",
                "grok-cli:access",
                "api:access",
            ],
            extra_authorize_params: &[],
            redirect_uri: None,
            callback_port: None,
            client_id_env: "PALICODE_XAI_OAUTH_CLIENT_ID",
        }),
    },
    Preset {
        name: "google",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        api_key_env: "GEMINI_API_KEY",
        default_model: "gemini-2.5-pro",
        models_url: Some("https://generativelanguage.googleapis.com/v1beta/openai/models"),
        kind: "openai_compatible",
        stream_usage: true,
        local: false,
        oauth: None,
    },
    Preset {
        name: "openrouter",
        base_url: "https://openrouter.ai/api/v1",
        api_key_env: "OPENROUTER_API_KEY",
        default_model: "anthropic/claude-sonnet-4.5",
        models_url: None,
        kind: "openai_compatible",
        stream_usage: true,
        local: false,
        oauth: None,
    },
    Preset {
        name: "groq",
        base_url: "https://api.groq.com/openai/v1",
        api_key_env: "GROQ_API_KEY",
        default_model: "llama-3.3-70b-versatile",
        models_url: None,
        kind: "openai_compatible",
        stream_usage: true,
        local: false,
        oauth: None,
    },
    Preset {
        name: "mistral",
        base_url: "https://api.mistral.ai/v1",
        api_key_env: "MISTRAL_API_KEY",
        default_model: "mistral-large-latest",
        models_url: None,
        kind: "openai_compatible",
        stream_usage: true,
        local: false,
        oauth: None,
    },
    Preset {
        name: "deepseek",
        base_url: "https://api.deepseek.com/v1",
        api_key_env: "DEEPSEEK_API_KEY",
        default_model: "deepseek-chat",
        models_url: None,
        kind: "openai_compatible",
        stream_usage: true,
        local: false,
        oauth: None,
    },
    Preset {
        name: "lmstudio",
        base_url: "http://localhost:1234/v1",
        api_key_env: "",
        default_model: "",
        models_url: None,
        kind: "openai_compatible",
        stream_usage: false,
        local: true,
        oauth: None,
    },
    Preset {
        name: "vllm",
        base_url: "http://localhost:8000/v1",
        api_key_env: "",
        default_model: "",
        models_url: None,
        kind: "openai_compatible",
        stream_usage: true,
        local: true,
        oauth: None,
    },
];

pub fn get(name: &str) -> Option<ProviderConfig> {
    let name = name.trim().to_ascii_lowercase();
    PRESETS
        .iter()
        .find(|preset| preset.name == name)
        .copied()
        .map(Preset::to_config)
}

/// OAuth endpoints for a preset, if it ships a public client or the user set
/// the client-id environment override.
pub fn oauth_for(name: &str) -> Option<OAuthEndpoints> {
    let name = name.trim().to_ascii_lowercase();
    PRESETS
        .iter()
        .find(|preset| preset.name == name)
        .and_then(|preset| preset.oauth)
        .and_then(OAuthPreset::endpoints)
}

pub fn names() -> Vec<&'static str> {
    PRESETS.iter().map(|preset| preset.name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_known_presets_case_insensitively() {
        let xai = get(" XAI ").expect("xai preset");
        assert_eq!(xai.name, "xai");
        assert_eq!(xai.base_url, "https://api.x.ai/v1");
        assert_eq!(xai.api_key_env, "XAI_API_KEY");
        assert_eq!(xai.kind, "openai_compatible");
        assert!(xai.stream_usage);
    }

    #[test]
    fn local_presets_need_no_credentials() {
        for name in ["lmstudio", "vllm"] {
            let preset = get(name).expect("local preset");
            assert!(preset.has_credentials(), "{name} should not require a key");
        }
    }

    #[test]
    fn anthropic_preset_uses_native_kind() {
        let anthopic = get("anthropic").expect("anthropic preset");
        assert_eq!(anthopic.kind, "anthropic");
        assert_eq!(anthopic.base_url, "https://api.anthropic.com");
    }

    #[test]
    fn opencode_go_preset_uses_the_go_gateway() {
        let go = get("opencode-go").expect("opencode-go preset");
        assert_eq!(go.base_url, "https://opencode.ai/inference/go/openai/v1");
        assert_eq!(go.api_key_env, "OPENCODE_API_KEY");
        assert_eq!(go.kind, "openai_compatible");
    }

    #[test]
    fn unknown_preset_is_none() {
        assert!(get("does-not-exist").is_none());
    }

    #[test]
    fn xai_exposes_browser_and_device_oauth_endpoints() {
        let xai = oauth_for("xai").expect("xai oauth");
        assert_eq!(xai.client_id, "b1a00492-073a-47ea-816f-4c329264a828");
        assert!(xai.device_authorization_url.is_some());
        assert!(xai.authorize_url.is_some());
        assert!(xai.scopes.iter().any(|scope| scope == "offline_access"));
    }

    #[test]
    fn presets_without_oauth_return_none() {
        // OpenAI ChatGPT OAuth tokens target the Codex Responses backend, which
        // this provider does not implement yet, so only API keys are offered.
        assert!(oauth_for("openai").is_none());
        assert!(oauth_for("deepseek").is_none());
    }

    #[test]
    fn names_are_unique() {
        let mut names = names();
        names.sort_unstable();
        let before = names.len();
        names.dedup();
        assert_eq!(before, names.len());
    }
}
