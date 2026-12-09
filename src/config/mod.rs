//! Configuration loading and environment overlays.
//!
//! The config lives at `~/.config/palicode/config.toml` (or
//! `$PALICODE_CONFIG`). Missing files are fine: built-in defaults are used.

use anyhow::{Context, Result, bail};
use globset::GlobBuilder;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "palicode";
pub const CONFIG_FILE: &str = "config.toml";
pub const EXAMPLE_CONFIG: &str = include_str!("../../assets/config.example.toml");

/// Update `<section>.<key> = <value>` in TOML text without rewriting the file.
///
/// Comments (including commented-out keys), unrelated keys, inline trailing
/// comments, spacing around `=`, and CRLF line endings are preserved. `value`
/// must already be rendered as TOML (for example `"dracula"` or `true`).
///
/// When the key is missing it is inserted as the first entry of the section;
/// when the section is missing an empty section is appended.
pub fn set_toml_value(text: &str, section: &str, key: &str, value: &str) -> String {
    let section = section.trim().to_ascii_lowercase();
    let crlf = text.contains("\r\n");
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let mut current = String::new();
    let mut header: Option<usize> = None;
    let mut replaced = false;
    for (index, line) in lines.iter_mut().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            current = trimmed[1..trimmed.len() - 1].trim().to_ascii_lowercase();
            if current == section {
                header = Some(index);
            }
            continue;
        }
        if current == section
            && !replaced
            && let Some(updated) = replace_assignment(line, key, value)
        {
            *line = updated;
            replaced = true;
        }
    }
    if !replaced {
        let assignment = format!("{key} = {value}");
        match header {
            Some(index) => lines.insert(index + 1, assignment),
            None => {
                if !lines.is_empty() {
                    lines.push(String::new());
                }
                lines.push(format!("[{section}]"));
                lines.push(assignment);
            }
        }
    }
    let separator = if crlf { "\r\n" } else { "\n" };
    let mut out = lines.join(separator);
    out.push_str(separator);
    out
}

/// Set a boolean under `[tui]`.
pub fn set_tui_bool(text: &str, key: &str, value: bool) -> String {
    set_toml_value(text, "tui", key, if value { "true" } else { "false" })
}

/// Replace the value of an active `key = ...` line, keeping leading spacing
/// and any trailing comment. Returns `None` when the line is not that key.
fn replace_assignment(line: &str, key: &str, value: &str) -> Option<String> {
    let (head, rest) = line.split_once('=')?;
    if head.trim() != key {
        return None;
    }
    let leading_len = rest.len() - rest.trim_start().len();
    let leading = &rest[..leading_len];
    let body = rest.trim_start();
    let value_end = if let Some(stripped) = body.strip_prefix('"') {
        stripped.find('"')? + 2
    } else {
        body.find(|ch: char| ch.is_whitespace() || ch == '#')
            .unwrap_or(body.len())
    };
    let trailing = &body[value_end..];
    Some(format!("{head}={leading}{value}{trailing}"))
}

/// Top-level configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: GeneralConfig,
    pub providers: ProvidersConfig,
    pub tools: ToolsConfig,
    pub permissions: PermissionsConfig,
    pub memory: MemoryConfig,
    pub web: WebConfig,
    pub lsp: LspConfig,
    pub mcp: McpConfig,
    pub hooks: HooksConfig,
    pub output: OutputConfig,
    pub keybindings: KeybindingsConfig,
    pub retention: RetentionConfig,
    pub sandbox: SandboxConfig,
    pub tui: TuiConfig,
    pub semantic: SemanticConfig,
    pub retrieval: RetrievalConfig,
    pub notifications: NotificationsConfig,
    pub telemetry: TelemetryConfig,
    /// Per-agent policy and capability overrides, keyed by agent name.
    pub agents: std::collections::BTreeMap<String, AgentPolicyConfig>,
    /// Enterprise managed policy, loaded from an OS-standard path.
    #[serde(skip)]
    pub managed: ManagedPolicy,
    /// False when `.palicode/` exists but the workspace has not been trusted.
    /// Project config, rules, and imports are ignored while this is false.
    #[serde(skip)]
    pub project_trusted: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            general: GeneralConfig::default(),
            providers: ProvidersConfig::default(),
            tools: ToolsConfig::default(),
            permissions: PermissionsConfig::default(),
            memory: MemoryConfig::default(),
            web: WebConfig::default(),
            lsp: LspConfig::default(),
            mcp: McpConfig::default(),
            hooks: HooksConfig::default(),
            output: OutputConfig::default(),
            keybindings: KeybindingsConfig::default(),
            retention: RetentionConfig::default(),
            sandbox: SandboxConfig::default(),
            tui: TuiConfig::default(),
            semantic: SemanticConfig::default(),
            retrieval: RetrievalConfig::default(),
            notifications: NotificationsConfig::default(),
            telemetry: TelemetryConfig::default(),
            agents: std::collections::BTreeMap::new(),
            managed: ManagedPolicy::default(),
            project_trusted: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TelemetryConfig {
    /// Export OTLP/HTTP metrics and logs. Off by default.
    pub enabled: bool,
    /// OTLP/HTTP base endpoint, e.g. `http://localhost:4318`.
    pub endpoint: String,
    pub service_name: String,
    /// Extra HTTP headers for the collector.
    pub headers: std::collections::BTreeMap<String, String>,
    /// Content gates. All default off.
    pub log_user_prompts: bool,
    pub log_tool_details: bool,
    pub log_tool_content: bool,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: "http://localhost:4318".to_string(),
            service_name: "palicode".to_string(),
            headers: std::collections::BTreeMap::new(),
            log_user_prompts: false,
            log_tool_details: false,
            log_tool_content: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ManagedPolicy {
    pub active: bool,
    pub path: Option<PathBuf>,
    pub disable_bypass_permissions: bool,
    pub disable_always_approve: bool,
    pub deny_rules: usize,
    pub ask_rules: usize,
    /// Non-fatal parse/read error for `policy check` and `doctor`.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentPolicyConfig {
    /// read-only | read-write | execute | all
    pub capability: Option<String>,
    pub policy: Vec<PolicyRule>,
    pub background: Option<bool>,
    pub max_depth: Option<usize>,
    pub max_steps: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub theme: String,
    pub approval_mode: ApprovalMode,
    pub log_level: String,
    /// Provider used when `--provider` / `$PALICODE_PROVIDER` are absent.
    pub default_provider: Option<String>,
    /// Model override used when `--model` / `$PALICODE_MODEL` are absent.
    pub default_model: Option<String>,
    /// Maximum provider round-trips per user turn (0 = unlimited).
    pub max_steps: usize,
    /// Maximum provider round-trips for a delegated subagent.
    pub max_subagent_steps: usize,
    /// Maximum output tokens per provider request (0 = auto from the catalog).
    pub max_output_tokens: u32,
    /// Stop a turn after this many absolute tool calls (0 = unlimited).
    pub max_tool_calls: u32,
    /// Per-tool result character cap inside the conversation.
    pub max_tool_result_chars: usize,
    /// Warn after this many consecutive unproductive tool calls (0 = off).
    pub no_progress_warn: u32,
    /// End the tool loop and write a final answer after this many
    /// consecutive unproductive calls (0 = off).
    pub no_progress_stop: u32,
    /// One-time nudge after this many read-only calls without a mutation
    /// (0 = off).
    pub research_reminder_calls: u32,
    /// Optional stronger model for the self-critique pass (empty = session model).
    pub critic_model: String,
    /// Replace the built-in system prompt.
    pub system_prompt: Option<String>,
    /// Force a context-window size instead of the model catalog (0 = catalog).
    pub context_window: u64,
    /// Compact history once the approximate character count exceeds this.
    pub compact_after_chars: usize,
    /// Number of recent messages kept verbatim when compacting.
    pub compact_keep_messages: usize,
    /// Optional command run after a turn that changed files (e.g. "cargo test").
    pub verify_command: Option<String>,
    /// Self-heal attempts when verification fails.
    pub verify_retries: usize,
    /// Run verification automatically after edits (default true).
    pub auto_verify: bool,
    /// Narrow test commands to impacted tests using the repo map.
    pub verify_impacted: bool,
    /// Candidate count for best-of-N diff selection (0 = auto: 3 for local).
    pub best_of_n: usize,
    /// Token budget shared by all best-of-N candidates.
    pub best_of_budget_tokens: u64,
    /// Run a review pass over the turn's diff before finishing.
    pub self_critique: bool,
    /// Stop a turn after this many seconds (0 = unlimited).
    pub max_turn_seconds: u64,
    /// Stop a turn after this many estimated tokens (0 = unlimited).
    pub max_turn_tokens: u64,
    /// Remind the model when edits fall outside the active plan step.
    pub scope_guard: bool,
    /// Write HANDOFF.md in the workspace when the TUI exits.
    pub handoff_on_exit: bool,
    /// Optional cost meter rates (USD per million tokens).
    pub input_cost_per_mtok: f64,
    pub output_cost_per_mtok: f64,
    /// Provider reasoning effort: low, medium, high, xhigh, or max.
    /// Sent to providers that support it; ignored elsewhere.
    pub reasoning_effort: Option<String>,
    /// Ask Anthropic to add prompt-cache breakpoints. Other providers cache
    /// automatically and ignore this.
    pub prompt_cache: bool,
    /// Capability profile. `auto` infers one from the provider: frontier
    /// providers get the full tool set, local runtimes get a small one.
    pub model_profile: ModelProfile,
}

/// How much of the harness a model is assumed to handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelProfile {
    /// Infer from the provider name.
    #[default]
    Auto,
    /// Every built-in tool.
    Full,
    /// A compact tool set for unknown/self-hosted models.
    Core,
    /// The smallest set, for Ollama/llama.cpp/LM Studio style models.
    Local,
}

impl ModelProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            ModelProfile::Auto => "auto",
            ModelProfile::Full => "full",
            ModelProfile::Core => "core",
            ModelProfile::Local => "local",
        }
    }
}

impl fmt::Display for ModelProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalMode {
    Suggest,
    #[serde(alias = "auto_edit", alias = "autoedit")]
    AutoEdit,
    /// Classifier/heuristic review: read-only and routine actions run, risky
    /// actions ask (or deny in non-interactive runs).
    Auto,
    #[serde(alias = "full_auto", alias = "fullauto", alias = "yolo")]
    FullAuto,
    /// Read-only analysis: every mutation, including shell commands that write,
    /// is denied.
    #[serde(alias = "read-only", alias = "readonly")]
    Plan,
    /// Allow read-only work and explicit allow rules; anything that would need
    /// a prompt is denied instead of blocking.
    #[serde(alias = "dontAsk", alias = "dont_ask", alias = "dontask")]
    DontAsk,
    /// Allow everything except built-in safety denials and protected paths.
    #[serde(
        alias = "bypassPermissions",
        alias = "bypass_permissions",
        alias = "bypass"
    )]
    BypassPermissions,
}

impl fmt::Display for ApprovalMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl ApprovalMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalMode::Suggest => "suggest",
            ApprovalMode::AutoEdit => "auto-edit",
            ApprovalMode::Auto => "auto",
            ApprovalMode::FullAuto => "full-auto",
            ApprovalMode::Plan => "plan",
            ApprovalMode::DontAsk => "dont-ask",
            ApprovalMode::BypassPermissions => "bypass-permissions",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value
            .trim()
            .to_ascii_lowercase()
            .replace(['_', ' '], "-")
            .as_str()
        {
            "suggest" | "default" | "ask" => Some(ApprovalMode::Suggest),
            "auto-edit" | "autoedit" | "edit" | "accept-edits" => Some(ApprovalMode::AutoEdit),
            "auto" | "auto-review" | "autoreview" => Some(ApprovalMode::Auto),
            "full-auto" | "fullauto" | "yolo" => Some(ApprovalMode::FullAuto),
            "plan" | "read-only" | "readonly" => Some(ApprovalMode::Plan),
            "dont-ask" | "dontask" | "deny" => Some(ApprovalMode::DontAsk),
            "bypass-permissions" | "bypasspermissions" | "bypass" | "unsafe" => {
                Some(ApprovalMode::BypassPermissions)
            }
            _ => None,
        }
    }
}

impl std::str::FromStr for ApprovalMode {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        Self::parse(value).with_context(|| {
            format!(
                "invalid approval mode '{value}' (expected suggest, auto-edit, auto, full-auto, plan, dont-ask, or bypass-permissions)"
            )
        })
    }
}

/// Normalize a reasoning-effort name shared by Anthropic and OpenAI-style APIs.
pub fn parse_effort(value: &str) -> Result<String> {
    let normalized = value.trim().to_ascii_lowercase().replace(['_', ' '], "-");
    match normalized.as_str() {
        "low" | "medium" | "high" | "max" => Ok(normalized),
        "xhigh" | "extra-high" | "extrahigh" => Ok("xhigh".to_string()),
        other => bail!("unknown reasoning effort '{other}'"),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProvidersConfig {
    pub list: Vec<ProviderConfig>,
}

/// An OpenAI-compatible endpoint (OpenCode Console, Ollama, LM Studio, ...).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub name: String,
    #[serde(rename = "type", default = "default_provider_kind")]
    pub kind: String,
    pub base_url: String,
    /// Name of the environment variable holding the API key.
    #[serde(default)]
    pub api_key_env: String,
    /// Literal API key. Prefer `api_key_env` or the Settings screen; this exists
    /// for local setups. Never serialized by `palicode config`.
    #[serde(default, skip_serializing)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub default_model: String,
    /// Optional override for the model-list endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_url: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Ask OpenAI to include token usage in the final stream chunk.
    #[serde(default)]
    pub stream_usage: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolsConfig {
    pub shell_timeout_secs: u64,
    pub max_output_bytes: usize,
    pub max_read_lines: usize,
    pub path_sandbox: bool,
    /// Defaults to the process working directory.
    pub sandbox_root: Option<PathBuf>,
    /// Shell used by the `run_shell` tool.
    pub shell: String,
    /// Source the user's aliases/functions/PATH once and reuse the snapshot.
    pub shell_snapshot: bool,
    /// Preserve the working directory between `run_shell` calls.
    pub persistent_cwd: bool,
    /// Directory for spilled tool output. Defaults to the platform data dir.
    pub spill_dir: Option<PathBuf>,
    /// Per-tool overrides keyed by tool name, e.g. `[tools.overrides.grep]`.
    pub overrides: std::collections::BTreeMap<String, ToolOverride>,
    /// Optional post-edit formatters under `[tools.formatters]`.
    pub formatters: FormattersConfig,
}

/// Run formatter commands after successful file mutations.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FormattersConfig {
    /// Disabled by default so formatting is always an explicit opt-in.
    pub enabled: bool,
    /// Timeout for one formatter command.
    pub timeout_secs: u64,
    pub rules: Vec<FormatterRule>,
}

impl Default for FormattersConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            timeout_secs: 30,
            rules: Vec::new(),
        }
    }
}

/// One formatter rule. `{file}` in `command` is replaced with the shell-quoted
/// absolute path; when omitted, the path is appended.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FormatterRule {
    /// File extensions without the dot, e.g. `["rs"]`.
    pub extensions: Vec<String>,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

/// Per-tool configuration under `[tools.overrides.<name>]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolOverride {
    /// Set to false to remove the tool from the registry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Output size cap for this tool (overrides tools.max_output_bytes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_cap_bytes: Option<usize>,
    /// Per-call timeout in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

/// Tool permission rules. Rules are checked after the built-in safety denies;
/// a matching deny always wins, otherwise the first matching allow/ask applies.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PermissionsConfig {
    pub rules: Vec<PermissionRule>,
    /// Ordered v2 policy rules (`action` + `resource` + `effect`). Last match
    /// wins within a scope; deny wins across scopes.
    pub policy: Vec<PolicyRule>,
    /// Claude-style shorthand lists. Each entry is a `Tool(specifier)` or a
    /// bare tool name.
    pub allow: Vec<String>,
    pub ask: Vec<String>,
    pub deny: Vec<String>,
    /// Extra roots the agent may touch, subject to `external_directory` policy.
    pub additional_directories: Vec<PathBuf>,
    /// Headless/CI helper: turn every would-be prompt into a denial.
    pub deny_instead_of_prompting: bool,
    pub auto_review: AutoReviewConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyRule {
    /// shell | read | edit | webfetch | mcp | subagent | skill |
    /// external_directory | process | plugin | *
    pub action: String,
    /// Glob matched against the action's resource (command, path, URL, ...).
    pub resource: String,
    pub effect: PermissionAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoReviewConfig {
    pub enabled: bool,
    /// Optional classifier model. Empty means heuristics only.
    pub model: String,
    /// Read-only shell commands can run without a prompt in auto mode.
    pub allow_read_only_shell: bool,
}

impl Default for AutoReviewConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            model: String::new(),
            allow_read_only_shell: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionRule {
    /// Glob matched against the tool name, e.g. "run_shell" or "write_*".
    pub tool: String,
    /// Optional glob matched against the tool subject (command, path, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    pub action: PermissionAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionAction {
    Allow,
    Ask,
    Deny,
}

/// Project-memory discovery (`PALICODE.md`, imports, `.palicode/rules`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    /// Load instruction files at all. Useful for scripted runs in sensitive
    /// repositories.
    pub enabled: bool,
    /// Maximum number of `@import` hops (the root file is depth 0).
    pub max_import_depth: usize,
    /// Globs excluded from `@import` expansion, relative to the importing file
    /// or workspace.
    pub exclude: Vec<String>,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_import_depth: 4,
            exclude: vec![
                ".git/**".to_string(),
                "node_modules/**".to_string(),
                "target/**".to_string(),
                ".venv/**".to_string(),
                "dist/**".to_string(),
                "build/**".to_string(),
                "*.lock".to_string(),
                "*.png".to_string(),
                "*.jpg".to_string(),
                "*.pdf".to_string(),
                "*.zip".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebConfig {
    pub enabled: bool,
    /// Empty means allow every domain not explicitly denied.
    pub allowed_domains: Vec<String>,
    pub denied_domains: Vec<String>,
    pub cache_ttl_secs: u64,
    pub max_bytes: usize,
    pub user_agent: String,
    pub search: WebSearchConfig,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allowed_domains: Vec::new(),
            denied_domains: Vec::new(),
            cache_ttl_secs: 900,
            max_bytes: 2 * 1024 * 1024,
            user_agent: format!("palicode/{}", env!("CARGO_PKG_VERSION")),
            search: WebSearchConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebSearchConfig {
    /// Web search is off unless explicitly enabled.
    pub enabled: bool,
    /// `duckduckgo`, `searxng`, `tavily`, `brave`, `exa`, or a custom JSON endpoint.
    pub provider: String,
    pub endpoint: Option<String>,
    pub api_key_env: String,
    pub max_results: usize,
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: "duckduckgo".to_string(),
            endpoint: None,
            api_key_env: String::new(),
            max_results: 8,
        }
    }
}

/// MCP servers exposed through `list_mcp_resources` / `read_mcp_resource`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    /// Server name -> stdio command. Connections are lazy.
    pub servers: std::collections::BTreeMap<String, McpServerConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    /// Executable to run (stdio transport).
    pub command: String,
    pub args: Vec<String>,
    pub env: std::collections::BTreeMap<String, String>,
    /// HTTP endpoint for the streamable HTTP transport.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// `stdio`, `http`/`streamable_http`, or `sse` (HTTP with SSE responses).
    /// Inferred from `url` when empty.
    pub transport: String,
    /// Extra HTTP headers for the HTTP transport.
    pub headers: std::collections::BTreeMap<String, String>,
    /// Send the stored MCP OAuth token as `Authorization: Bearer`.
    pub oauth: bool,
    /// OAuth token endpoint used to refresh an expired access token.
    pub oauth_token_url: String,
    pub oauth_client_id: String,
    /// Environment variable holding the OAuth client secret.
    pub oauth_client_secret_env: String,
    pub oauth_scope: String,
    /// Environment variable holding a bearer token (alternative to `oauth`).
    pub token_env: String,
    /// Request timeout in seconds (default 30).
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LspConfig {
    pub enabled: bool,
    pub command: String,
    pub args: Vec<String>,
    pub language_id: String,
    pub timeout_secs: u64,
    /// Per-language servers keyed by name, e.g. `[lsp.servers.rust]`.
    pub servers: std::collections::BTreeMap<String, LspServerConfig>,
}

/// One language-server definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LspServerConfig {
    pub command: String,
    pub args: Vec<String>,
    /// File extensions without the dot, e.g. `["rs"]`. Inferred from the server
    /// key when empty (`rust` -> `rs`, `python` -> `py`, ...).
    pub extensions: Vec<String>,
    pub language_id: String,
    pub timeout_secs: u64,
    /// Files that mark the workspace root (e.g. `Cargo.toml`).
    pub root_markers: Vec<String>,
}

impl Default for LspServerConfig {
    fn default() -> Self {
        Self {
            command: String::new(),
            args: Vec::new(),
            extensions: Vec::new(),
            language_id: String::new(),
            timeout_secs: 15,
            root_markers: Vec::new(),
        }
    }
}

impl LspConfig {
    pub fn is_enabled(&self) -> bool {
        self.enabled || !self.servers.is_empty()
    }

    /// Resolve the server and language id for a file extension.
    pub fn server_for_extension(
        &self,
        extension: &str,
    ) -> Option<(String, LspServerConfig, String)> {
        let extension = extension.trim_start_matches('.').to_ascii_lowercase();
        for (name, server) in &self.servers {
            if server.command.trim().is_empty() {
                continue;
            }
            let extensions = if server.extensions.is_empty() {
                inferred_extensions(name)
            } else {
                server.extensions.clone()
            };
            if extensions.iter().any(|candidate| {
                candidate
                    .trim_start_matches('.')
                    .eq_ignore_ascii_case(&extension)
            }) {
                let language_id = if server.language_id.trim().is_empty() {
                    name.to_string()
                } else {
                    server.language_id.clone()
                };
                return Some((name.clone(), server.clone(), language_id));
            }
        }
        if self.enabled && !self.command.trim().is_empty() {
            let language_id = if self.language_id.trim().is_empty() {
                infer_language_id(&extension)
            } else {
                self.language_id.clone()
            };
            return Some((
                "default".to_string(),
                LspServerConfig {
                    command: self.command.clone(),
                    args: self.args.clone(),
                    extensions: vec![extension],
                    language_id: language_id.clone(),
                    timeout_secs: self.timeout_secs,
                    root_markers: Vec::new(),
                },
                language_id,
            ));
        }
        if self.enabled {
            return preset_for_extension(&extension);
        }
        None
    }
}

/// Built-in language servers used when `[lsp] enabled = true` and no explicit
/// server matches. The binary must be installed; palicode never downloads it.
fn preset_for_extension(extension: &str) -> Option<(String, LspServerConfig, String)> {
    let (name, command, args, extensions, language_id, root_markers) = match extension {
        "rs" => (
            "rust",
            "rust-analyzer",
            &[][..],
            &["rs"][..],
            "rust",
            &["Cargo.toml"][..],
        ),
        "py" | "pyi" => (
            "python",
            "pyright-langserver",
            &["--stdio"][..],
            &["py", "pyi"][..],
            "python",
            &["pyproject.toml", "setup.py", "requirements.txt"][..],
        ),
        "ts" | "tsx" | "mts" | "cts" => (
            "typescript",
            "typescript-language-server",
            &["--stdio"][..],
            &["ts", "tsx", "mts", "cts"][..],
            "typescript",
            &["tsconfig.json", "package.json"][..],
        ),
        "js" | "jsx" | "mjs" | "cjs" => (
            "javascript",
            "typescript-language-server",
            &["--stdio"][..],
            &["js", "jsx", "mjs", "cjs"][..],
            "javascript",
            &["jsconfig.json", "package.json"][..],
        ),
        "go" => ("go", "gopls", &[][..], &["go"][..], "go", &["go.mod"][..]),
        "c" | "h" => (
            "c",
            "clangd",
            &[][..],
            &["c", "h"][..],
            "c",
            &["compile_commands.json", "CMakeLists.txt", "Makefile"][..],
        ),
        "cc" | "cpp" | "cxx" | "hpp" => (
            "cpp",
            "clangd",
            &[][..],
            &["cc", "cpp", "cxx", "hpp"][..],
            "cpp",
            &["compile_commands.json", "CMakeLists.txt", "Makefile"][..],
        ),
        "java" => (
            "java",
            "jdtls",
            &[][..],
            &["java"][..],
            "java",
            &["pom.xml", "build.gradle", "settings.gradle"][..],
        ),
        "rb" => (
            "ruby",
            "ruby-lsp",
            &[][..],
            &["rb"][..],
            "ruby",
            &["Gemfile"][..],
        ),
        "php" => (
            "php",
            "intelephense",
            &["--stdio"][..],
            &["php"][..],
            "php",
            &["composer.json"][..],
        ),
        "lua" => (
            "lua",
            "lua-language-server",
            &[][..],
            &["lua"][..],
            "lua",
            &[".luarc.json", "stylua.toml"][..],
        ),
        "sh" | "bash" | "zsh" => (
            "bash",
            "bash-language-server",
            &["start"][..],
            &["sh", "bash", "zsh"][..],
            "shellscript",
            &[".shellcheckrc"][..],
        ),
        "yaml" | "yml" => (
            "yaml",
            "yaml-language-server",
            &["--stdio"][..],
            &["yaml", "yml"][..],
            "yaml",
            &[".yamllint"][..],
        ),
        "json" | "jsonc" => (
            "json",
            "vscode-json-language-server",
            &["--stdio"][..],
            &["json", "jsonc"][..],
            "json",
            &["package.json"][..],
        ),
        _ => return None,
    };
    Some((
        name.to_string(),
        LspServerConfig {
            command: command.to_string(),
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            extensions: extensions.iter().map(|ext| (*ext).to_string()).collect(),
            language_id: language_id.to_string(),
            timeout_secs: 15,
            root_markers: root_markers
                .iter()
                .map(|marker| (*marker).to_string())
                .collect(),
        },
        language_id.to_string(),
    ))
}

fn inferred_extensions(name: &str) -> Vec<String> {
    match name.to_ascii_lowercase().as_str() {
        "rust" | "rust-analyzer" => vec!["rs".to_string()],
        "python" | "pyright" | "pylsp" => vec!["py".to_string(), "pyi".to_string()],
        "typescript" | "tsserver" => {
            vec![
                "ts".to_string(),
                "tsx".to_string(),
                "mts".to_string(),
                "cts".to_string(),
            ]
        }
        "javascript" | "js" => vec!["js".to_string(), "jsx".to_string(), "mjs".to_string()],
        "go" | "gopls" => vec!["go".to_string()],
        "c" | "clangd" => vec!["c".to_string(), "h".to_string()],
        "cpp" | "c++" => vec![
            "cpp".to_string(),
            "cc".to_string(),
            "cxx".to_string(),
            "hpp".to_string(),
        ],
        "java" => vec!["java".to_string()],
        "ruby" | "solargraph" => vec!["rb".to_string()],
        "php" | "intelephense" => vec!["php".to_string()],
        "lua" => vec!["lua".to_string()],
        "bash" | "shell" => vec!["sh".to_string(), "bash".to_string(), "zsh".to_string()],
        "json" => vec!["json".to_string(), "jsonc".to_string()],
        "yaml" => vec!["yaml".to_string(), "yml".to_string()],
        "html" => vec!["html".to_string(), "htm".to_string()],
        "css" => vec!["css".to_string(), "scss".to_string()],
        _ => Vec::new(),
    }
}

fn infer_language_id(extension: &str) -> String {
    match extension {
        "rs" => "rust",
        "py" | "pyi" => "python",
        "ts" | "tsx" | "mts" | "cts" => "typescript",
        "js" | "jsx" | "mjs" => "javascript",
        "go" => "go",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" => "cpp",
        "java" => "java",
        "rb" => "ruby",
        "php" => "php",
        "lua" => "lua",
        "sh" | "bash" | "zsh" => "shellscript",
        "json" | "jsonc" => "json",
        "yaml" | "yml" => "yaml",
        "html" | "htm" => "html",
        "css" | "scss" => "css",
        _ => extension,
    }
    .to_string()
}

impl Default for LspConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            command: String::new(),
            args: Vec::new(),
            language_id: "rust".to_string(),
            timeout_secs: 15,
            servers: std::collections::BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HooksConfig {
    pub enabled: bool,
    pub rules: Vec<HookRule>,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            rules: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HookEvent {
    #[serde(rename = "SessionStart")]
    SessionStart,
    #[serde(rename = "SessionEnd")]
    SessionEnd,
    #[serde(rename = "UserPromptSubmit")]
    UserPromptSubmit,
    #[serde(rename = "PreToolUse")]
    PreToolUse,
    #[serde(rename = "PostToolUse")]
    PostToolUse,
    #[serde(rename = "PostToolUseFailure")]
    PostToolUseFailure,
    #[serde(rename = "PermissionDenied")]
    PermissionDenied,
    #[serde(rename = "PreCompact")]
    PreCompact,
    #[serde(rename = "PostCompact")]
    PostCompact,
    #[serde(rename = "Stop")]
    Stop,
    #[serde(rename = "StopFailure")]
    StopFailure,
    #[serde(rename = "StopCancelled")]
    StopCancelled,
    #[serde(rename = "SubagentStart")]
    SubagentStart,
    #[serde(rename = "SubagentStop")]
    SubagentStop,
    #[serde(rename = "WorktreeCreate")]
    WorktreeCreate,
    #[serde(rename = "WorktreeRemove")]
    WorktreeRemove,
    #[serde(rename = "FileChanged")]
    FileChanged,
    #[serde(rename = "PreSkillShellCommand")]
    PreSkillShellCommand,
    #[serde(rename = "Notification")]
    Notification,
}

impl HookEvent {
    pub fn as_str(self) -> &'static str {
        match self {
            HookEvent::SessionStart => "SessionStart",
            HookEvent::SessionEnd => "SessionEnd",
            HookEvent::UserPromptSubmit => "UserPromptSubmit",
            HookEvent::PreToolUse => "PreToolUse",
            HookEvent::PostToolUse => "PostToolUse",
            HookEvent::PostToolUseFailure => "PostToolUseFailure",
            HookEvent::PermissionDenied => "PermissionDenied",
            HookEvent::PreCompact => "PreCompact",
            HookEvent::PostCompact => "PostCompact",
            HookEvent::Stop => "Stop",
            HookEvent::StopFailure => "StopFailure",
            HookEvent::StopCancelled => "StopCancelled",
            HookEvent::SubagentStart => "SubagentStart",
            HookEvent::SubagentStop => "SubagentStop",
            HookEvent::WorktreeCreate => "WorktreeCreate",
            HookEvent::WorktreeRemove => "WorktreeRemove",
            HookEvent::FileChanged => "FileChanged",
            HookEvent::PreSkillShellCommand => "PreSkillShellCommand",
            HookEvent::Notification => "Notification",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookRule {
    pub event: HookEvent,
    /// Glob matched against the tool name (PreToolUse/PostToolUse) or other
    /// event-specific subject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    /// `command` (default) or `http`.
    #[serde(rename = "type", default = "default_hook_type")]
    pub kind: String,
    #[serde(default)]
    pub command: String,
    /// HTTP endpoint for `type = "http"`.
    #[serde(default)]
    pub url: String,
    /// Treat a timeout or transport failure as a block.
    #[serde(default)]
    pub fail_closed: bool,
    /// HTTP headers for `type = "http"`.
    #[serde(default)]
    pub headers: std::collections::BTreeMap<String, String>,
    #[serde(default = "default_hook_timeout")]
    pub timeout_secs: u64,
}

fn default_hook_type() -> String {
    "command".to_string()
}

fn default_hook_timeout() -> u64 {
    10
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputConfig {
    /// `default`, `concise`, or `verbose`. Appended to the system prompt.
    pub style: String,
    /// Optional command whose stdout is shown as the TUI status line. The
    /// structured JSON payload is written to stdin.
    pub status_line_command: Option<String>,
    /// Built-in status segments used when no command is configured.
    pub status_line_segments: Vec<String>,
    /// Minimum time between status-line refreshes, in milliseconds.
    pub status_line_refresh_ms: u64,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            style: "default".to_string(),
            status_line_command: None,
            status_line_segments: vec![
                "mode".to_string(),
                "model".to_string(),
                "git".to_string(),
                "context".to_string(),
                "cost".to_string(),
            ],
            status_line_refresh_ms: 1_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KeybindingsConfig {
    pub quit: String,
    pub help: String,
    pub new_session: String,
    pub toggle_diff: String,
    pub focus_chat: String,
    pub focus_sessions: String,
    pub focus_agents: String,
    pub cycle_agent: String,
}

impl Default for KeybindingsConfig {
    fn default() -> Self {
        Self {
            quit: "q".to_string(),
            help: "?".to_string(),
            new_session: "n".to_string(),
            toggle_diff: "d".to_string(),
            focus_chat: "c".to_string(),
            focus_sessions: "s".to_string(),
            focus_agents: "a".to_string(),
            cycle_agent: "ctrl+g".to_string(),
        }
    }
}

impl KeybindingsConfig {
    pub fn matches(binding: &str, code: crossterm::event::KeyCode, control: bool) -> bool {
        let binding = binding.trim().to_ascii_lowercase();
        let (binding_control, binding) = match binding.strip_prefix("ctrl+") {
            Some(rest) => (true, rest),
            None => (false, binding.as_str()),
        };
        if control != binding_control {
            return false;
        }
        let expected = match binding {
            "enter" => Some(crossterm::event::KeyCode::Enter),
            "esc" => Some(crossterm::event::KeyCode::Esc),
            "tab" => Some(crossterm::event::KeyCode::Tab),
            "space" => Some(crossterm::event::KeyCode::Char(' ')),
            value => value.chars().next().map(crossterm::event::KeyCode::Char),
        };
        expected.is_some_and(|expected| expected == code)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RetentionConfig {
    /// Delete sessions and transient files older than this many days.
    pub days: u64,
    /// Optional debug log file.
    pub log_file: Option<PathBuf>,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            days: 30,
            log_file: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxConfig {
    /// Wrap shell commands in an OS sandbox when a backend is available.
    pub enabled: bool,
    /// `auto`, `bwrap`, `sandbox-exec`, or `none`.
    pub backend: String,
    /// Allow network access inside the sandbox.
    pub allow_network: bool,
    /// Advisory domain allowlist (enforced only by a backend that supports it).
    pub network_allowlist: Vec<String>,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: "auto".to_string(),
            allow_network: true,
            network_allowlist: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum LayoutMode {
    /// Content-first: full-width transcript, chrome lives in overlays.
    #[default]
    Focus,
    /// The classic three-column project / chat / rail layout.
    Panes,
}

impl fmt::Display for LayoutMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Focus => "focus",
            Self::Panes => "panes",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum MotionMode {
    #[default]
    Full,
    Reduced,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum MathMode {
    #[default]
    Unicode,
    Raw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SpinnerMode {
    #[default]
    Verbs,
    Dots,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum IconSet {
    #[default]
    Unicode,
    Ascii,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ColorMode {
    #[default]
    Auto,
    Always,
    Never,
}

/// How much collapsed tool output is shown by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ToolDensity {
    /// Header plus one output line.
    Compact,
    /// Header plus two output lines (the historical default).
    #[default]
    Normal,
    /// Header plus eight output lines.
    Verbose,
}

impl ToolDensity {
    /// The next density in the compact → normal → verbose ring.
    pub fn next(self) -> Self {
        match self {
            Self::Compact => Self::Normal,
            Self::Normal => Self::Verbose,
            Self::Verbose => Self::Compact,
        }
    }

    /// Number of collapsed output lines to render.
    pub fn collapsed_lines(self) -> usize {
        match self {
            Self::Compact => 1,
            Self::Normal => 2,
            Self::Verbose => 8,
        }
    }
}

impl fmt::Display for ToolDensity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Compact => "compact",
            Self::Normal => "normal",
            Self::Verbose => "verbose",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TuiConfig {
    pub mouse: bool,
    /// Enable j/k selection in modal lists and overlays (default true).
    pub vim_nav: bool,
    pub layout: LayoutMode,
    pub motion: MotionMode,
    pub math: MathMode,
    pub spinner: SpinnerMode,
    pub icons: IconSet,
    pub timestamps: bool,
    pub tool_tail_lines: u8,
    /// Collapsed tool-card output density.
    pub tool_density: ToolDensity,
    pub code_wrap: bool,
    pub queue: bool,
    pub color: ColorMode,
    /// Use a blue/orange pair for diff `+`/`-` so meaning never depends on
    /// red/green hue alone. Plain mode is unaffected.
    pub colorblind_diff: bool,
    /// Panes layout: sidebar width in columns (0 = auto, clamped 22..40).
    pub sidebar_width: u16,
    /// Panes layout: rail width in columns (0 = auto, clamped 28..48).
    pub rail_width: u16,
    /// Panes layout: initial rail tab (agents | todos | diff | tools).
    pub rail_tab: String,
}

impl TuiConfig {
    /// True when motion effects should animate.
    pub fn motion_enabled(&self) -> bool {
        self.motion == MotionMode::Full
            && std::env::var_os("PALICODE_MOTION").is_none_or(|value| {
                !matches!(
                    value.to_string_lossy().to_ascii_lowercase().as_str(),
                    "off" | "0" | "false" | "none"
                )
            })
    }

    /// True when reduced-motion behavior applies.
    pub fn reduced_motion(&self) -> bool {
        self.motion == MotionMode::Reduced
            || std::env::var_os("PALICODE_MOTION").is_some_and(|value| {
                matches!(
                    value.to_string_lossy().to_ascii_lowercase().as_str(),
                    "reduced" | "reduce"
                )
            })
    }
}

/// Opt-in semantic index (local embeddings).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SemanticConfig {
    /// Build/use the semantic index. Off by default (opt-in).
    pub enabled: bool,
    /// `ollama` is the only built-in embedding provider.
    pub provider: String,
    pub model: String,
    pub base_url: String,
    /// Allow a non-local embedding endpoint. Off by default: no off-box calls.
    pub allow_remote: bool,
    pub max_files: usize,
    pub max_chunks: usize,
    pub chunk_lines: usize,
}

impl Default for SemanticConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: "ollama".to_string(),
            model: "nomic-embed-text".to_string(),
            base_url: "http://127.0.0.1:11434".to_string(),
            allow_remote: false,
            max_files: 10_000,
            max_chunks: 20_000,
            chunk_lines: 80,
        }
    }
}

/// Opt-in chat/webhook notifications.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationsConfig {
    /// Slack incoming webhook URL.
    pub slack_webhook: String,
    /// Discord incoming webhook URL.
    pub discord_webhook: String,
    pub on_approval: bool,
    pub on_error: bool,
    pub on_turn_end: bool,
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            slack_webhook: String::new(),
            discord_webhook: String::new(),
            on_approval: true,
            on_error: true,
            on_turn_end: false,
        }
    }
}

/// Hybrid retrieval settings (semantic + keyword).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RetrievalConfig {
    pub enabled: bool,
    /// Inject a small retrieval context at the start of turns.
    pub auto: bool,
    pub top_k: usize,
    pub budget_tokens: usize,
}

impl Default for RetrievalConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto: false,
            top_k: 8,
            budget_tokens: 1_200,
        }
    }
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            theme: "mono-dark".to_string(),
            approval_mode: ApprovalMode::Suggest,
            log_level: "warn".to_string(),
            default_provider: None,
            default_model: None,
            max_steps: 0,
            max_subagent_steps: 32,
            max_output_tokens: 0,
            max_tool_calls: 0,
            max_tool_result_chars: 24_000,
            no_progress_warn: 4,
            no_progress_stop: 8,
            research_reminder_calls: 24,
            critic_model: String::new(),
            system_prompt: None,
            context_window: 0,
            compact_after_chars: 120_000,
            compact_keep_messages: 12,
            verify_command: None,
            verify_retries: 1,
            auto_verify: true,
            verify_impacted: true,
            best_of_n: 0,
            best_of_budget_tokens: 150_000,
            self_critique: true,
            max_turn_seconds: 0,
            max_turn_tokens: 0,
            scope_guard: true,
            handoff_on_exit: true,
            input_cost_per_mtok: 0.0,
            output_cost_per_mtok: 0.0,
            reasoning_effort: None,
            prompt_cache: true,
            model_profile: ModelProfile::Auto,
        }
    }
}

impl Default for ProvidersConfig {
    fn default() -> Self {
        Self {
            list: default_providers(),
        }
    }
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            shell_timeout_secs: 120,
            max_output_bytes: 60_000,
            max_read_lines: 2_000,
            path_sandbox: true,
            sandbox_root: None,
            shell: if cfg!(windows) {
                "powershell".to_string()
            } else {
                "/bin/sh".to_string()
            },
            shell_snapshot: true,
            persistent_cwd: true,
            spill_dir: None,
            overrides: std::collections::BTreeMap::new(),
            formatters: FormattersConfig::default(),
        }
    }
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            mouse: true,
            vim_nav: true,
            layout: LayoutMode::Focus,
            motion: MotionMode::Reduced,
            math: MathMode::Unicode,
            spinner: SpinnerMode::Dots,
            icons: IconSet::Unicode,
            timestamps: true,
            tool_tail_lines: 3,
            tool_density: ToolDensity::Normal,
            code_wrap: true,
            queue: true,
            color: ColorMode::Auto,
            colorblind_diff: false,
            sidebar_width: 0,
            rail_width: 0,
            rail_tab: "agents".to_string(),
        }
    }
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            kind: default_provider_kind(),
            base_url: String::new(),
            api_key_env: String::new(),
            api_key: None,
            default_model: String::new(),
            models_url: None,
            enabled: true,
            stream_usage: false,
        }
    }
}

fn default_provider_kind() -> String {
    "openai_compatible".to_string()
}

fn default_true() -> bool {
    true
}

fn default_providers() -> Vec<ProviderConfig> {
    vec![
        ProviderConfig {
            name: "opencode".to_string(),
            base_url: "https://opencode.ai/inference/openai/v1".to_string(),
            api_key_env: "OPENCODE_API_KEY".to_string(),
            default_model: "deepseek-v4.1-flash".to_string(),
            models_url: Some("https://opencode.ai/inference/v1/models".to_string()),
            stream_usage: true,
            ..ProviderConfig::default()
        },
        ProviderConfig {
            name: "ollama".to_string(),
            base_url: default_ollama_base_url(),
            default_model: "qwen3.5:9b".to_string(),
            ..ProviderConfig::default()
        },
    ]
}

fn default_ollama_base_url() -> String {
    std::env::var("OLLAMA_HOST")
        .ok()
        .filter(|host| !host.trim().is_empty())
        .map(|host| normalize_ollama_host(&host))
        .unwrap_or_else(|| "http://localhost:11434/v1".to_string())
}

impl ProviderConfig {
    /// Resolve the API key, preferring the environment over a literal value.
    pub fn api_key(&self) -> Option<String> {
        if !self.api_key_env.is_empty()
            && let Ok(value) = std::env::var(&self.api_key_env)
            && !value.trim().is_empty()
        {
            return Some(value.trim().to_string());
        }
        if let Some(key) = self
            .api_key
            .as_ref()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
        {
            return Some(key);
        }
        // Settings stores keys outside config.toml (user-only permissions).
        let stored = crate::credentials::key_for(&self.name);
        if stored.is_some() {
            return stored;
        }
        // OpenCode Go and Console share one API key, but credentials are saved
        // under the provider name the user connected. Let `opencode-go` (and
        // other opencode variants) reuse the key stored for `opencode`.
        if self.name != crate::credentials::OPENCODE_PROVIDER
            && self.name.starts_with(crate::credentials::OPENCODE_PROVIDER)
        {
            return crate::credentials::key_for(crate::credentials::OPENCODE_PROVIDER);
        }
        None
    }

    /// True when no credential is required, or one is configured.
    pub fn has_credentials(&self) -> bool {
        self.api_key_env.is_empty() && self.api_key.is_none() || self.api_key().is_some()
    }

    pub fn models_url(&self) -> String {
        match &self.models_url {
            Some(url) if !url.trim().is_empty() => url.trim().to_string(),
            _ => format!("{}/models", self.base_url.trim_end_matches('/')),
        }
    }
}

impl Config {
    /// Default config path, honouring `$PALICODE_CONFIG`.
    pub fn path() -> Result<PathBuf> {
        if let Some(path) = std::env::var_os("PALICODE_CONFIG")
            && !path.is_empty()
        {
            return Ok(PathBuf::from(path));
        }
        let base = dirs::config_dir().context("cannot determine config directory")?;
        Ok(base.join(APP_NAME).join(CONFIG_FILE))
    }

    pub fn load_from_optional(path: &Path, required: bool) -> Result<Self> {
        let mut config = if path.is_file() {
            Self::read_file(path)?
        } else if required {
            bail!("config file {} does not exist", path.display());
        } else {
            Config::default()
        };

        config.apply_env();
        config.validate()?;
        Ok(config)
    }

    fn read_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("invalid config {}", path.display()))
    }

    fn read_value(path: &Path) -> Result<toml::Value> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        toml::from_str::<toml::Value>(&text)
            .with_context(|| format!("invalid config {}", path.display()))
    }

    /// Load the user config, layer the trusted project config on top, then
    /// apply environment variables. CLI flags are applied by the caller and
    /// therefore win over everything here.
    pub fn load_hierarchy_from(user_path: &Path, cwd: &Path) -> Result<Self> {
        let trusted = crate::trust::is_trusted(cwd);
        Self::load_hierarchy_with_trust(user_path, cwd, trusted)
    }

    /// Load the hierarchy with an explicit trust decision. Tests use this to
    /// avoid depending on the machine's trust file.
    pub fn load_hierarchy_with_trust(user_path: &Path, cwd: &Path, trusted: bool) -> Result<Self> {
        let mut value = if user_path.is_file() {
            Self::read_value(user_path)?
        } else {
            toml::Value::Table(Default::default())
        };

        let project_path = cwd.join(".palicode").join(CONFIG_FILE);
        let has_project = project_path.is_file()
            || cwd.join(".palicode").join("rules").is_dir()
            || cwd.join(".claude").join("settings.json").is_file();
        if project_path.is_file() {
            if trusted {
                let project = Self::read_value(&project_path)?;
                merge_values(&mut value, project, "");
            } else {
                tracing::warn!(
                    path = %project_path.display(),
                    "project config ignored: workspace is not trusted (run `palicode trust`)"
                );
            }
        }

        // Optional Claude-style settings compatibility. These are only read
        // after trust, exactly like project config/rules.
        if trusted {
            for settings in [
                cwd.join(".claude").join("settings.json"),
                cwd.join(".claude").join("settings.local.json"),
            ] {
                merge_claude_settings(&mut value, &settings);
            }
        }

        let mut config: Config = value.try_into().context("invalid merged configuration")?;
        apply_managed_policy(&mut config);
        config.project_trusted = trusted || !has_project;
        config.apply_env();
        config.validate()?;
        Ok(config)
    }

    /// Refuse modes disabled by enterprise managed policy.
    pub fn enforce_managed_locks(&self) -> Result<()> {
        if self.managed.disable_bypass_permissions
            && self.general.approval_mode == ApprovalMode::BypassPermissions
        {
            bail!("bypass-permissions is disabled by enterprise managed policy");
        }
        Ok(())
    }

    /// Insert a rule into the project config, creating `.palicode/config.toml`
    /// and `.palicode/` as needed. Used by "don't ask again" approvals.
    pub fn add_project_rule(cwd: &Path, rule: &PermissionRule) -> Result<PathBuf> {
        let dir = cwd.join(".palicode");
        let path = dir.join(CONFIG_FILE);
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;

        let mut root = if path.is_file() {
            Self::read_value(&path)?
        } else {
            toml::Value::Table(Default::default())
        };
        let table = root
            .as_table_mut()
            .context("project config root must be a table")?;
        let permissions = table
            .entry("permissions")
            .or_insert_with(|| toml::Value::Table(Default::default()))
            .as_table_mut()
            .context("permissions must be a table")?;
        let rules = permissions
            .entry("rules")
            .or_insert_with(|| toml::Value::Array(Vec::new()))
            .as_array_mut()
            .context("permissions.rules must be an array")?;
        let mut entry = toml::value::Table::new();
        entry.insert("tool".to_string(), toml::Value::String(rule.tool.clone()));
        if let Some(pattern) = &rule.pattern {
            entry.insert("pattern".to_string(), toml::Value::String(pattern.clone()));
        }
        entry.insert(
            "action".to_string(),
            toml::Value::String(match rule.action {
                PermissionAction::Allow => "allow".to_string(),
                PermissionAction::Ask => "ask".to_string(),
                PermissionAction::Deny => "deny".to_string(),
            }),
        );
        let value = toml::Value::Table(entry);
        if !rules.iter().any(|existing| existing == &value) {
            rules.push(value);
        }
        let text = toml::to_string_pretty(&root).context("cannot serialize project config")?;
        std::fs::write(&path, text).with_context(|| format!("cannot write {}", path.display()))?;
        Ok(path)
    }

    /// Environment variables override file values.
    pub fn apply_env(&mut self) {
        if let Ok(host) = std::env::var("OLLAMA_HOST")
            && !host.trim().is_empty()
        {
            let url = normalize_ollama_host(&host);
            match self.providers.list.iter_mut().find(|p| p.name == "ollama") {
                Some(provider) => provider.base_url = url,
                None => self.providers.list.push(ProviderConfig {
                    name: "ollama".to_string(),
                    base_url: url,
                    ..ProviderConfig::default()
                }),
            }
        }

        if let Ok(value) = std::env::var("PALICODE_PROVIDER")
            && !value.trim().is_empty()
        {
            self.general.default_provider = Some(value.trim().to_string());
        }
        if let Ok(value) = std::env::var("PALICODE_MODEL")
            && !value.trim().is_empty()
        {
            self.general.default_model = Some(value.trim().to_string());
        }
        if let Ok(value) = std::env::var("PALICODE_LOG")
            && !value.trim().is_empty()
        {
            self.general.log_level = value.trim().to_string();
        }
        if let Ok(value) = std::env::var("PALICODE_SANDBOX")
            && let Some(enabled) = parse_bool(&value)
        {
            self.tools.path_sandbox = enabled;
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.enforce_managed_locks()?;
        if self.general.max_subagent_steps < 2 {
            bail!("general.max_subagent_steps must be at least 2");
        }
        if self.general.max_tool_result_chars < 1_000 {
            bail!("general.max_tool_result_chars must be at least 1000");
        }
        if self.general.compact_after_chars < 1_000 {
            bail!("general.compact_after_chars must be at least 1000");
        }
        if self.general.compact_keep_messages < 2 {
            bail!("general.compact_keep_messages must be at least 2");
        }
        if self.general.verify_retries > 10 {
            bail!("general.verify_retries must be at most 10");
        }
        if self.general.input_cost_per_mtok < 0.0 || self.general.output_cost_per_mtok < 0.0 {
            bail!("cost rates must not be negative");
        }
        if let Some(effort) = &self.general.reasoning_effort {
            parse_effort(effort).with_context(
                || "general.reasoning_effort must be low, medium, high, xhigh, or max",
            )?;
        }
        if self.memory.max_import_depth > 16 {
            bail!("memory.max_import_depth must be at most 16");
        }
        if self.web.max_bytes < 1_024 {
            bail!("web.max_bytes must be at least 1024");
        }
        for (name, server) in &self.lsp.servers {
            if server.command.trim().is_empty() {
                bail!("lsp.servers.{name}.command must not be empty");
            }
        }
        if !matches!(
            self.output.style.trim().to_ascii_lowercase().as_str(),
            "default" | "concise" | "verbose"
        ) {
            bail!("output.style must be default, concise, or verbose");
        }
        for (index, hook) in self.hooks.rules.iter().enumerate() {
            if hook.kind.eq_ignore_ascii_case("http") {
                if hook.url.trim().is_empty() {
                    bail!("hooks.rules[{index}].url must not be empty for http hooks");
                }
            } else if hook.command.trim().is_empty() {
                bail!("hooks.rules[{index}].command must not be empty");
            }
            if hook.timeout_secs == 0 || hook.timeout_secs > 600 {
                bail!("hooks.rules[{index}].timeout_secs must be between 1 and 600");
            }
            if let Some(matcher) = &hook.matcher {
                validate_glob(matcher)
                    .with_context(|| format!("hooks.rules[{index}].matcher is not a valid glob"))?;
            }
        }
        if self.tools.shell_timeout_secs == 0 {
            bail!("tools.shell_timeout_secs must be greater than zero");
        }
        if self.tools.max_output_bytes < 256 {
            bail!("tools.max_output_bytes must be at least 256");
        }
        if self.tools.max_read_lines == 0 {
            bail!("tools.max_read_lines must be greater than zero");
        }
        if self.tools.shell.trim().is_empty() {
            bail!("tools.shell must not be empty");
        }
        if self.providers.list.is_empty() {
            bail!("at least one provider must be configured");
        }

        for (index, rule) in self.permissions.rules.iter().enumerate() {
            if rule.tool.trim().is_empty() {
                bail!("permissions.rules[{index}].tool must not be empty");
            }
            validate_glob(&rule.tool)
                .with_context(|| format!("permissions.rules[{index}].tool is not a valid glob"))?;
            if let Some(pattern) = &rule.pattern {
                if pattern.trim().is_empty() {
                    bail!("permissions.rules[{index}].pattern must not be empty");
                }
                validate_glob(pattern).with_context(|| {
                    format!("permissions.rules[{index}].pattern is not a valid glob")
                })?;
            }
        }

        let mut seen = HashSet::new();
        for provider in &self.providers.list {
            if provider.name.trim().is_empty() {
                bail!("provider name must not be empty");
            }
            if !seen.insert(provider.name.as_str()) {
                bail!("duplicate provider name '{}'", provider.name);
            }
            if !matches!(
                provider.kind.as_str(),
                "openai_compatible" | "openai" | "anthropic" | "claude"
            ) {
                bail!(
                    "provider '{}' has unsupported type '{}' (expected openai_compatible or anthropic)",
                    provider.name,
                    provider.kind
                );
            }
            if !provider.base_url.starts_with("http://")
                && !provider.base_url.starts_with("https://")
            {
                bail!(
                    "provider '{}' base_url must start with http:// or https://",
                    provider.name
                );
            }
        }
        Ok(())
    }

    pub fn provider(&self, name: &str) -> Option<&ProviderConfig> {
        self.providers.list.iter().find(|p| p.name == name)
    }

    pub fn enabled_providers(&self) -> impl Iterator<Item = &ProviderConfig> {
        self.providers.list.iter().filter(|p| p.enabled)
    }

    /// Write the commented example config. Returns the path written.
    pub fn init(path: &Path, force: bool) -> Result<PathBuf> {
        if path.exists() && !force {
            bail!(
                "{} already exists (use --force to overwrite)",
                path.display()
            );
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        std::fs::write(path, EXAMPLE_CONFIG)
            .with_context(|| format!("cannot write {}", path.display()))?;
        Ok(path.to_path_buf())
    }

    pub fn to_toml(&self) -> Result<String> {
        toml::to_string_pretty(self).context("cannot serialize config")
    }
}

/// Accept `host:port`, `http://host`, or a full base URL and return `.../v1`.
pub fn normalize_ollama_host(input: &str) -> String {
    let mut host = input.trim().to_string();
    if !host.starts_with("http://") && !host.starts_with("https://") {
        host = format!("http://{host}");
    }
    while host.ends_with('/') {
        host.pop();
    }
    if host.ends_with("/v1") || host.contains("/v1/") {
        host
    } else {
        format!("{host}/v1")
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Managed policy is deny/ask-only. It is loaded last and can never grant
/// access or override a built-in safety denial.
fn apply_managed_policy(config: &mut Config) {
    let Some(path) = managed_config_path() else {
        return;
    };
    apply_managed_file(config, &path);
}

fn apply_managed_file(config: &mut Config, path: &Path) {
    config.managed.active = true;
    config.managed.path = Some(path.to_path_buf());
    let managed = match load_managed_file(path) {
        Ok(managed) => managed,
        Err(err) => {
            let message = format!("{err:#}");
            tracing::warn!(path = %path.display(), error = %message, "ignoring invalid managed policy");
            config.managed.error = Some(message);
            return;
        }
    };
    config.managed.disable_bypass_permissions = managed.disable_bypass_permissions;
    config.managed.disable_always_approve = managed.disable_always_approve;
    let policy: Vec<PolicyRule> = managed
        .permissions
        .policy
        .into_iter()
        .filter(|rule| rule.effect != PermissionAction::Allow)
        .collect();
    let rules: Vec<PermissionRule> = managed
        .permissions
        .rules
        .into_iter()
        .filter(|rule| rule.action != PermissionAction::Allow)
        .collect();
    config.managed.deny_rules = policy
        .iter()
        .filter(|rule| rule.effect == PermissionAction::Deny)
        .count()
        + rules
            .iter()
            .filter(|rule| rule.action == PermissionAction::Deny)
            .count()
        + managed.permissions.deny.len();
    config.managed.ask_rules = policy
        .iter()
        .filter(|rule| rule.effect == PermissionAction::Ask)
        .count()
        + rules
            .iter()
            .filter(|rule| rule.action == PermissionAction::Ask)
            .count()
        + managed.permissions.ask.len();
    config.permissions.policy.extend(policy);
    config.permissions.rules.extend(rules);
    config.permissions.deny.extend(managed.permissions.deny);
    config.permissions.ask.extend(managed.permissions.ask);
    config.permissions.deny_instead_of_prompting |= managed.permissions.deny_instead_of_prompting;
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ManagedFile {
    disable_bypass_permissions: bool,
    disable_always_approve: bool,
    permissions: PermissionsConfig,
}

fn load_managed_file(path: &Path) -> Result<ManagedFile> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read managed policy {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("invalid managed policy {}", path.display()))
}

fn managed_config_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PALICODE_MANAGED_CONFIG") {
        let path = PathBuf::from(path);
        if !path.as_os_str().is_empty() {
            return Some(path);
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "macos")]
    {
        candidates.push(PathBuf::from(
            "/Library/Application Support/palicode/managed.toml",
        ));
        candidates.push(PathBuf::from("/Library/Preferences/palicode/managed.toml"));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        candidates.push(PathBuf::from("/etc/palicode/managed.toml"));
        candidates.push(PathBuf::from("/etc/xdg/palicode/managed.toml"));
    }
    #[cfg(windows)]
    {
        if let Some(base) = std::env::var_os("ProgramData") {
            candidates.push(PathBuf::from(base).join("palicode").join("managed.toml"));
        }
        if let Some(base) = std::env::var_os("ProgramFiles") {
            candidates.push(PathBuf::from(base).join("palicode").join("managed.toml"));
        }
    }
    candidates.into_iter().find(|path| path.is_file())
}

fn merge_values(base: &mut toml::Value, overlay: toml::Value, prefix: &str) {
    match (base, overlay) {
        (toml::Value::Table(base_table), toml::Value::Table(overlay_table)) => {
            for (key, value) in overlay_table {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                match base_table.get_mut(&key) {
                    Some(existing) => {
                        let concatenate = matches!(
                            path.as_str(),
                            "permissions.rules"
                                | "permissions.allow"
                                | "permissions.ask"
                                | "permissions.deny"
                        );
                        if concatenate {
                            if let (toml::Value::Array(base_items), toml::Value::Array(items)) =
                                (&mut *existing, value)
                            {
                                base_items.extend(items);
                            }
                        } else {
                            merge_values(existing, value, &path);
                        }
                    }
                    None => {
                        base_table.insert(key, value);
                    }
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

/// Read the `permissions.allow/ask/deny` arrays from a Claude settings file.
fn merge_claude_settings(target: &mut toml::Value, path: &Path) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
        tracing::warn!(path = %path.display(), "ignoring invalid Claude settings file");
        return;
    };
    let Some(permissions) = json.get("permissions") else {
        return;
    };
    let Some(table) = target.as_table_mut() else {
        return;
    };
    let permissions_table = table
        .entry("permissions")
        .or_insert_with(|| toml::Value::Table(Default::default()));
    let Some(permissions_table) = permissions_table.as_table_mut() else {
        return;
    };
    for key in ["allow", "ask", "deny"] {
        let Some(values) = permissions.get(key).and_then(serde_json::Value::as_array) else {
            continue;
        };
        let entry = permissions_table
            .entry(key)
            .or_insert_with(|| toml::Value::Array(Vec::new()));
        let Some(items) = entry.as_array_mut() else {
            continue;
        };
        for value in values {
            if let Some(text) = value.as_str() {
                let text = toml::Value::String(text.to_string());
                if !items.contains(&text) {
                    items.push(text);
                }
            }
        }
    }
}

fn validate_glob(pattern: &str) -> Result<()> {
    GlobBuilder::new(pattern)
        .literal_separator(false)
        .backslash_escape(false)
        .build()
        .with_context(|| format!("invalid glob '{pattern}'"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_contain_opencode_and_ollama() {
        let config = Config::default();
        assert!(config.provider("opencode").is_some());
        assert!(config.provider("ollama").is_some());
        assert!(config.tools.path_sandbox);
        assert!(config.general.prompt_cache);
        assert!(config.general.reasoning_effort.is_none());
    }

    #[test]
    fn normalizes_reasoning_effort() {
        assert_eq!(parse_effort(" LOW ").unwrap(), "low");
        assert_eq!(parse_effort("extra-high").unwrap(), "xhigh");
        assert!(parse_effort("turbo").is_err());
    }

    #[test]
    fn managed_policy_is_deny_only_and_sets_locks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("managed.toml");
        std::fs::write(
            &path,
            r#"
disable_bypass_permissions = true
disable_always_approve = true

[permissions]
deny = ["Bash(curl *)"]

[[permissions.policy]]
action = "shell"
resource = "git push *"
effect = "deny"

[[permissions.policy]]
action = "read"
resource = "*"
effect = "allow"

[[permissions.rules]]
tool = "run_shell"
pattern = "rm *"
action = "deny"

[[permissions.rules]]
tool = "run_shell"
pattern = "npm *"
action = "allow"
"#,
        )
        .unwrap();
        let mut config = Config::default();
        apply_managed_file(&mut config, &path);
        assert!(config.managed.active);
        assert!(config.managed.disable_bypass_permissions);
        assert!(config.managed.disable_always_approve);
        assert_eq!(config.managed.deny_rules, 3);
        assert_eq!(config.managed.ask_rules, 0);
        assert_eq!(config.permissions.policy.len(), 1);
        assert_eq!(config.permissions.policy[0].effect, PermissionAction::Deny);
        assert_eq!(config.permissions.rules.len(), 1);
        assert_eq!(config.permissions.rules[0].action, PermissionAction::Deny);
        assert_eq!(config.permissions.deny.len(), 1);

        config.general.approval_mode = ApprovalMode::BypassPermissions;
        assert!(config.validate().is_err());
    }

    #[test]
    fn lsp_presets_work_when_enabled_without_explicit_servers() {
        let mut config = Config::default();
        config.lsp.enabled = true;
        config.validate().unwrap();
        let (name, server, language) = config.lsp.server_for_extension("rs").unwrap();
        assert_eq!(name, "rust");
        assert_eq!(server.command, "rust-analyzer");
        assert_eq!(language, "rust");
        let (name, server, _) = config.lsp.server_for_extension("ts").unwrap();
        assert_eq!(name, "typescript");
        assert_eq!(server.command, "typescript-language-server");
        assert!(config.lsp.server_for_extension("txt").is_none());
    }

    #[test]
    fn lsp_servers_can_replace_the_legacy_command() {
        let mut config = Config::default();
        config.lsp.enabled = true;
        config.lsp.servers.insert(
            "rust".to_string(),
            LspServerConfig {
                command: "rust-analyzer".to_string(),
                extensions: vec!["rs".to_string()],
                ..Default::default()
            },
        );
        config.validate().unwrap();
        let (name, _, language) = config.lsp.server_for_extension("rs").unwrap();
        assert_eq!(name, "rust");
        assert_eq!(language, "rust");
    }

    #[test]
    fn parses_partial_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[general]
approval_mode = "full-auto"
max_steps = 7

[[providers.list]]
name = "local"
type = "openai_compatible"
base_url = "http://localhost:11434/v1"
default_model = "qwen2.5-coder:7b"

[tools]
path_sandbox = false

[permissions]
[[permissions.rules]]
tool = "run_shell"
pattern = "git push*"
action = "ask"
"#,
        )
        .unwrap();

        let config = Config::load_from_optional(&path, true).unwrap();
        assert_eq!(config.general.approval_mode, ApprovalMode::FullAuto);
        assert_eq!(config.general.max_steps, 7);
        assert!(!config.tools.path_sandbox);
        assert_eq!(config.providers.list.len(), 1);
        assert_eq!(config.providers.list[0].name, "local");
        assert_eq!(config.permissions.rules.len(), 1);
        assert_eq!(config.permissions.rules[0].action, PermissionAction::Ask);
    }

    #[test]
    fn parses_tui_layout_and_motion_knobs() {
        let config: Config = toml::from_str(
            "[tui]\nlayout = \"panes\"\nmotion = \"off\"\nmath = \"raw\"\nspinner = \"none\"\nicons = \"ascii\"\ntool_tail_lines = 5\ntool_density = \"verbose\"\nqueue = false\nsidebar_width = 26\nrail_width = 34\nrail_tab = \"diff\"\n",
        )
        .unwrap();
        assert_eq!(config.tui.layout, LayoutMode::Panes);
        assert_eq!(config.tui.motion, MotionMode::Off);
        assert_eq!(config.tui.math, MathMode::Raw);
        assert_eq!(config.tui.spinner, SpinnerMode::None);
        assert_eq!(config.tui.icons, IconSet::Ascii);
        assert_eq!(config.tui.tool_tail_lines, 5);
        assert_eq!(config.tui.tool_density, ToolDensity::Verbose);
        assert!(!config.tui.queue);
        assert_eq!(config.tui.sidebar_width, 26);
        assert_eq!(config.tui.rail_width, 34);
        assert_eq!(config.tui.rail_tab, "diff");
        let default = Config::default();
        assert_eq!(default.tui.layout, LayoutMode::Focus);
        assert_eq!(default.tui.math, MathMode::Unicode);
        assert_eq!(default.tui.icons, IconSet::Unicode);
        assert_eq!(default.tui.motion, MotionMode::Reduced);
        assert_eq!(default.tui.tool_density, ToolDensity::Normal);
        assert!(default.tui.queue);
        assert!(!default.tui.colorblind_diff);
        assert_eq!(default.tui.sidebar_width, 0);
        assert_eq!(default.tui.rail_width, 0);
        assert_eq!(default.tui.rail_tab, "agents");
    }

    #[test]
    fn set_toml_value_replaces_only_the_active_key() {
        let text =
            "[general]\n# theme = \"old\"\ntheme = \"mono-dark\"  # keep me\nmodel = \"x\"\n";
        let updated = set_toml_value(text, "general", "theme", "\"dracula\"");
        assert!(updated.contains("# theme = \"old\""));
        assert!(updated.contains("theme = \"dracula\"  # keep me"));
        assert!(updated.contains("model = \"x\""));
    }

    #[test]
    fn set_toml_value_inserts_into_an_existing_section() {
        let text = "[general]\nmodel = \"x\"\n\n[tui]\nmouse = true\n";
        let updated = set_toml_value(text, "general", "theme", "\"gruvbox\"");
        assert!(updated.contains("[general]\ntheme = \"gruvbox\"\nmodel = \"x\""));
        assert!(updated.contains("[tui]\nmouse = true"));
    }

    #[test]
    fn set_toml_value_appends_a_missing_section() {
        let updated = set_toml_value(
            "[tui]\nmouse = true\n",
            "general",
            "theme",
            "\"tokyo-night\"",
        );
        assert!(updated.contains("[tui]\nmouse = true"));
        assert!(updated.contains("[general]\ntheme = \"tokyo-night\""));
    }

    #[test]
    fn set_toml_value_preserves_crlf_and_unquoted_values() {
        let text = "[tui]\r\nmouse = true  # keep\r\ncolor = \"auto\"\r\n";
        let updated = set_tui_bool(text, "mouse", false);
        assert!(updated.contains("mouse = false  # keep"));
        assert!(updated.contains("color = \"auto\""));
        assert_eq!(
            updated.matches("\r\n").count(),
            updated.matches('\n').count()
        );
    }

    #[test]
    fn set_tui_bool_inserts_colorblind_diff() {
        let updated = set_tui_bool("[tui]\nmouse = true\n", "colorblind_diff", true);
        assert!(updated.contains("[tui]\ncolorblind_diff = true\nmouse = true"));
        let parsed: Config = toml::from_str(&updated).unwrap();
        assert!(parsed.tui.colorblind_diff);
    }

    #[test]
    fn normalizes_ollama_hosts() {
        assert_eq!(
            normalize_ollama_host("localhost:11434"),
            "http://localhost:11434/v1"
        );
        assert_eq!(
            normalize_ollama_host("http://localhost:11434/v1/"),
            "http://localhost:11434/v1"
        );
        assert_eq!(
            normalize_ollama_host("https://ollama.example.com"),
            "https://ollama.example.com/v1"
        );
    }

    #[test]
    fn rejects_duplicate_provider_names() {
        let mut config = Config::default();
        config.providers.list.push(config.providers.list[0].clone());
        assert!(config.validate().is_err());
    }

    #[test]
    fn serialized_config_never_contains_secrets() {
        let mut config = Config::default();
        config.providers.list[0].api_key = Some("sk-super-secret".to_string());
        let toml = config.to_toml().unwrap();
        assert!(!toml.contains("sk-super-secret"));
    }

    #[test]
    fn project_config_merges_over_user_and_concatenates_rules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let user = root.join("user.toml");
        std::fs::write(
            &user,
            r#"
[general]
max_steps = 5
[permissions]
[[permissions.rules]]
tool = "Bash(git push *)"
action = "allow"
"#,
        )
        .unwrap();
        let project_dir = root.join(".palicode");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(
            project_dir.join("config.toml"),
            r#"
[general]
max_steps = 9
[permissions]
[[permissions.rules]]
tool = "Bash(git push *)"
action = "deny"
"#,
        )
        .unwrap();

        let config = Config::load_hierarchy_with_trust(&user, &root, true).unwrap();
        assert_eq!(config.general.max_steps, 9);
        assert_eq!(config.permissions.rules.len(), 2);
        assert!(config.project_trusted);
        let engine = crate::approval::PermissionEngine::new(
            ApprovalMode::FullAuto,
            &config.permissions,
            &root,
        );
        assert!(matches!(
            engine.check(
                "run_shell",
                &serde_json::json!({"command": "git push origin"}),
                false,
                false
            ),
            crate::approval::Decision::Deny(_)
        ));
    }

    #[test]
    fn untrusted_project_config_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let user = root.join("user.toml");
        std::fs::write(&user, "[general]\nmax_steps = 5\n").unwrap();
        let project_dir = root.join(".palicode");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(
            project_dir.join("config.toml"),
            "[general]\nmax_steps = 99\n",
        )
        .unwrap();

        let config = Config::load_hierarchy_with_trust(&user, &root, false).unwrap();
        assert_eq!(config.general.max_steps, 5);
        assert!(!config.project_trusted);
    }

    #[test]
    fn parses_keybindings_and_matches_keys() {
        let text = "[keybindings]\nquit = \"x\"\nhelp = \"ctrl+h\"\n";
        let config: Config = toml::from_str(text).unwrap();
        assert_eq!(config.keybindings.quit, "x");
        // A config without `cycle_agent` keeps the serde default.
        assert_eq!(config.keybindings.cycle_agent, "ctrl+g");
        assert!(KeybindingsConfig::matches(
            &config.keybindings.cycle_agent,
            crossterm::event::KeyCode::Char('g'),
            true
        ));
        assert!(KeybindingsConfig::matches(
            "x",
            crossterm::event::KeyCode::Char('x'),
            false
        ));
        assert!(KeybindingsConfig::matches(
            "ctrl+h",
            crossterm::event::KeyCode::Char('h'),
            true
        ));
        assert!(!KeybindingsConfig::matches(
            "q",
            crossterm::event::KeyCode::Char('x'),
            false
        ));
    }

    #[test]
    fn unlimited_agent_loop_and_split_limits() {
        let config = Config::default();
        assert_eq!(config.general.max_steps, 0);
        assert_eq!(config.general.max_subagent_steps, 32);
        assert_eq!(config.general.no_progress_warn, 4);
        assert_eq!(config.general.no_progress_stop, 8);
        config.validate().unwrap();

        let mut invalid = Config::default();
        invalid.general.max_subagent_steps = 1;
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn parses_hooks_web_and_lsp_sections() {
        let text = r#"
[web]
denied_domains = ["evil.example"]
[web.search]
enabled = true
provider = "searxng"
[lsp]
enabled = true
command = "rust-analyzer"
[[hooks.rules]]
event = "PreToolUse"
matcher = "edit_file|write_file"
command = "exit 2"
timeout_secs = 3
[output]
style = "concise"
"#;
        let mut config: Config = toml::from_str(text).unwrap();
        config.apply_env();
        config.validate().unwrap();
        assert_eq!(config.web.denied_domains, vec!["evil.example"]);
        assert!(config.web.search.enabled);
        assert!(config.lsp.enabled);
        assert_eq!(config.hooks.rules.len(), 1);
        assert_eq!(config.hooks.rules[0].event, HookEvent::PreToolUse);
        assert_eq!(config.output.style, "concise");
    }

    #[test]
    fn parses_approval_modes() {
        assert_eq!(ApprovalMode::parse("suggest"), Some(ApprovalMode::Suggest));
        assert_eq!(
            ApprovalMode::parse("AUTO-EDIT"),
            Some(ApprovalMode::AutoEdit)
        );
        assert_eq!(ApprovalMode::parse("yolo"), Some(ApprovalMode::FullAuto));
        assert_eq!(ApprovalMode::parse("plan"), Some(ApprovalMode::Plan));
        assert_eq!(ApprovalMode::parse("dontAsk"), Some(ApprovalMode::DontAsk));
        assert_eq!(
            ApprovalMode::parse("bypassPermissions"),
            Some(ApprovalMode::BypassPermissions)
        );
        assert_eq!(ApprovalMode::parse("nope"), None);
        let aliases: Config = toml::from_str("[general]\napproval_mode = \"dontAsk\"\n").unwrap();
        assert_eq!(aliases.general.approval_mode, ApprovalMode::DontAsk);
        let aliases: Config =
            toml::from_str("[general]\napproval_mode = \"bypassPermissions\"\n").unwrap();
        assert_eq!(
            aliases.general.approval_mode,
            ApprovalMode::BypassPermissions
        );
    }

    #[test]
    fn parses_model_profiles() {
        let config: Config = toml::from_str("[general]\nmodel_profile = \"local\"\n").unwrap();
        assert_eq!(config.general.model_profile, ModelProfile::Local);
        let config: Config = toml::from_str("[general]\nmodel_profile = \"core\"\n").unwrap();
        assert_eq!(config.general.model_profile, ModelProfile::Core);
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config.general.model_profile, ModelProfile::Auto);
    }

    #[test]
    fn validates_permission_rules() {
        let mut config = Config::default();
        config.permissions.rules.push(PermissionRule {
            tool: "run_shell".to_string(),
            pattern: Some("git push*".to_string()),
            action: PermissionAction::Ask,
        });
        config.validate().unwrap();

        config.permissions.rules.push(PermissionRule {
            tool: String::new(),
            pattern: None,
            action: PermissionAction::Deny,
        });
        assert!(config.validate().is_err());
    }
}
