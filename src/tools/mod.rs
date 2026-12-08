//! Tool abstraction and registry.
//!
//! Every tool receives a [`ToolContext`] which enforces the path sandbox and
//! supplies limits (output size, timeouts).

pub mod ask;
pub mod background;
pub mod batch;
#[cfg(feature = "code-mode")]
pub mod code_mode;
pub mod edit_match;
pub mod file_history;
pub mod file_state;
pub mod fs;
pub mod git;
pub mod lsp;
pub mod mcp;
pub mod media;
pub mod patch;
pub mod plan;
pub mod process;
pub mod repo_map;
pub mod retrieve;
pub mod sandbox;
pub mod search;
pub mod shell;
pub mod shell_state;
pub mod subagent_tools;
pub mod symbol_edit;
pub mod task;
pub mod test;
pub mod todo;
pub mod web;
#[cfg(windows)]
pub mod winjob;

use crate::config::{LspConfig, ModelProfile, ToolsConfig, WebConfig};
use crate::util::path::{display_path, resolve_path, resolve_path_with_roots};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

use self::background::ProcessRegistry;
use self::file_history::FileHistory;
use self::file_state::FileStateCache;
use self::shell_state::ShellState;

/// Shared, sandboxed execution context for tools.
#[derive(Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    /// `None` disables path sandboxing.
    pub sandbox_root: Option<PathBuf>,
    /// Extra roots allowed by `permissions.additional_directories`.
    pub additional_roots: Vec<PathBuf>,
    /// When true, paths under `additional_roots` are allowed; the permission
    /// engine still decides whether they need approval.
    pub allow_external: bool,
    pub shell: String,
    pub shell_timeout: Duration,
    pub max_output_bytes: usize,
    pub max_read_lines: usize,
    /// Installed by the agent for the `task` tool.
    pub subagent: Option<Arc<dyn task::SubagentRunner>>,
    pub web: WebConfig,
    pub lsp: LspConfig,
    /// Lazy per-language language-server processes.
    pub lsp_clients: Arc<crate::tools::lsp::LspManager>,
    pub sandbox: crate::config::SandboxConfig,
    /// Per-tool enable/timeout/output-cap overrides.
    pub tool_overrides: BTreeMap<String, crate::config::ToolOverride>,
    /// Optional post-edit formatters.
    pub formatters: crate::config::FormattersConfig,
    /// Lazily-connected MCP servers (resource tools).
    pub mcp: Arc<crate::tools::mcp::McpManager>,
    /// Read-before-edit snapshots, shared with subagents.
    pub files: Arc<Mutex<FileStateCache>>,
    /// Per-turn original contents, powering `/rewind`.
    pub history: Arc<Mutex<FileHistory>>,
    /// Interactive question channel installed for `ask_user`.
    pub asker: Option<Arc<dyn crate::approval::Asker>>,
    /// Persistent shell cwd and one-time alias/function snapshot.
    pub shell_state: Arc<Mutex<ShellState>>,
    pub processes: ProcessRegistry,
    pub spill_root: PathBuf,
    pub session_id: String,
    /// Active model id (set by the agent for local skill telemetry).
    pub model: String,
    /// Semantic index settings (set by the agent).
    pub semantic: crate::config::SemanticConfig,
    /// Hybrid retrieval settings (set by the agent).
    pub retrieval: crate::config::RetrievalConfig,
    pub skills: Arc<Mutex<crate::skills::SkillRegistry>>,
    pub agents: Arc<Mutex<crate::agents::AgentRegistry>>,
    /// Session todo list shared by `todo_write`, `todo_read`, and the TUI.
    pub todos: Arc<Mutex<Vec<todo::TodoItem>>>,
    /// Optional live output channel installed by the TUI.
    pub progress_tx: Option<tokio::sync::mpsc::UnboundedSender<ToolProgress>>,
    /// Per-call progress reporter installed by the agent executor.
    pub progress: Option<Arc<ProgressReporter>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone)]
pub struct ToolProgress {
    pub tool_id: String,
    pub tail: String,
}

#[derive(Debug)]
struct ProgressState {
    last: Instant,
    lines: std::collections::VecDeque<String>,
    partial: String,
    last_sent: String,
}

/// Throttled rolling tail of a running tool's output.
#[derive(Debug)]
pub struct ProgressReporter {
    tx: tokio::sync::mpsc::UnboundedSender<ToolProgress>,
    tool_id: String,
    state: Mutex<ProgressState>,
}

impl ProgressReporter {
    pub fn new(
        tx: tokio::sync::mpsc::UnboundedSender<ToolProgress>,
        tool_id: impl Into<String>,
    ) -> Self {
        Self {
            tx,
            tool_id: tool_id.into(),
            state: Mutex::new(ProgressState {
                last: Instant::now() - Duration::from_secs(1),
                lines: std::collections::VecDeque::new(),
                partial: String::new(),
                last_sent: String::new(),
            }),
        }
    }

    pub fn report(&self, stream: OutputStream, chunk: &str) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let text = strip_ansi(chunk);
        let prefix = match stream {
            OutputStream::Stdout => "",
            OutputStream::Stderr => "! ",
        };
        for ch in text.chars() {
            match ch {
                '\n' | '\r' => {
                    if !state.partial.is_empty() {
                        let line = format!("{prefix}{}", state.partial.trim_end());
                        push_line(&mut state, line);
                        state.partial.clear();
                    }
                }
                '\t' => state.partial.push_str("  "),
                ch if !ch.is_control() => state.partial.push(ch),
                _ => {}
            }
            if state.partial.chars().count() > 240 {
                let line = format!("{prefix}{}", state.partial.trim_end());
                push_line(&mut state, line);
                state.partial.clear();
            }
        }
        if state.last.elapsed() < Duration::from_millis(100) {
            return;
        }
        let mut tail: Vec<&str> = state.lines.iter().map(String::as_str).collect();
        if !state.partial.is_empty() {
            tail.push(state.partial.trim_end());
        }
        let tail = tail.join("\n");
        if tail.is_empty() || tail == state.last_sent {
            return;
        }
        state.last = Instant::now();
        state.last_sent = tail.clone();
        let _ = self.tx.send(ToolProgress {
            tool_id: self.tool_id.clone(),
            tail,
        });
    }
}

fn push_line(state: &mut ProgressState, line: String) {
    if line.trim().is_empty() {
        return;
    }
    state.lines.push_back(line);
    while state.lines.len() > 8 {
        state.lines.pop_front();
    }
}

/// Remove ANSI escape sequences from streamed tool output.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.next() {
                Some('[') => {
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {}
                None => break,
            }
            continue;
        }
        out.push(ch);
    }
    out
}

impl std::fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolContext")
            .field("cwd", &self.cwd)
            .field("sandbox_root", &self.sandbox_root)
            .field("shell", &self.shell)
            .field("shell_timeout", &self.shell_timeout)
            .field("max_output_bytes", &self.max_output_bytes)
            .field("max_read_lines", &self.max_read_lines)
            .field("subagent", &self.subagent.is_some())
            .finish()
    }
}

impl ToolContext {
    #[cfg(test)]
    pub fn from_config(cwd: &Path, config: &ToolsConfig) -> Result<Self> {
        Self::from_config_full(
            cwd,
            config,
            &WebConfig::default(),
            &LspConfig::default(),
            &crate::config::SandboxConfig::default(),
            &crate::config::McpConfig::default(),
            true,
        )
    }

    pub fn from_config_full(
        cwd: &Path,
        config: &ToolsConfig,
        web: &WebConfig,
        lsp: &LspConfig,
        sandbox: &crate::config::SandboxConfig,
        mcp: &crate::config::McpConfig,
        trusted: bool,
    ) -> Result<Self> {
        let cwd = cwd
            .canonicalize()
            .with_context(|| format!("cannot resolve working directory {}", cwd.display()))?;
        if !cwd.is_dir() {
            bail!("working directory {} is not a directory", cwd.display());
        }

        let sandbox_root = if config.path_sandbox {
            let root = match &config.sandbox_root {
                Some(root) if root.is_absolute() => root.clone(),
                Some(root) => cwd.join(root),
                None => cwd.clone(),
            };
            let root = root
                .canonicalize()
                .with_context(|| format!("cannot resolve sandbox root {}", root.display()))?;
            if !cwd.starts_with(&root) {
                bail!(
                    "working directory {} is outside sandbox_root {}",
                    cwd.display(),
                    root.display()
                );
            }
            Some(root)
        } else {
            None
        };

        let spill_root = config
            .spill_dir
            .clone()
            .or_else(|| {
                dirs::data_local_dir()
                    .map(|base| base.join(crate::config::APP_NAME).join("tool-results"))
            })
            .unwrap_or_else(|| cwd.join(".palicode").join("tool-results"));
        let shell_state =
            ShellState::new(cwd.clone(), config.shell_snapshot, config.persistent_cwd);
        let skills = Arc::new(Mutex::new(crate::skills::SkillRegistry::load(
            &cwd, trusted,
        )));
        let agents = Arc::new(Mutex::new(crate::agents::AgentRegistry::load(
            &cwd, trusted,
        )));
        Ok(Self {
            cwd,
            sandbox_root,
            additional_roots: Vec::new(),
            allow_external: false,
            shell: config.shell.clone(),
            shell_timeout: Duration::from_secs(config.shell_timeout_secs),
            max_output_bytes: config.max_output_bytes,
            max_read_lines: config.max_read_lines,
            subagent: None,
            web: web.clone(),
            lsp: lsp.clone(),
            lsp_clients: Arc::new(crate::tools::lsp::LspManager::new()),
            sandbox: sandbox.clone(),
            tool_overrides: config.overrides.clone(),
            formatters: config.formatters.clone(),
            mcp: Arc::new(crate::tools::mcp::McpManager::new(mcp.servers.clone())),
            files: Arc::new(Mutex::new(FileStateCache::default())),
            history: Arc::new(Mutex::new(FileHistory::new())),
            asker: None,
            shell_state: Arc::new(Mutex::new(shell_state)),
            processes: ProcessRegistry::new(),
            spill_root,
            session_id: "default".to_string(),
            model: String::new(),
            semantic: crate::config::SemanticConfig::default(),
            retrieval: crate::config::RetrievalConfig::default(),
            skills,
            agents,
            todos: Arc::new(Mutex::new(Vec::new())),
            progress_tx: None,
            progress: None,
        })
    }

    pub fn set_session_id(&mut self, id: impl Into<String>) {
        self.session_id = id.into();
    }

    /// Clone this context rooted at another directory (e.g. a worktree).
    pub fn relocate(&self, cwd: &Path) -> Result<Self> {
        let cwd = cwd
            .canonicalize()
            .with_context(|| format!("cannot resolve {}", cwd.display()))?;
        let mut ctx = self.clone();
        ctx.cwd = cwd.clone();
        if ctx.sandbox_root.is_some() {
            ctx.sandbox_root = Some(cwd.clone());
        }
        ctx.shell_state = Arc::new(Mutex::new(ShellState::new(cwd, true, true)));
        Ok(ctx)
    }

    /// Write oversized tool output to disk and return a preview that points to it.
    pub fn spill_output(&self, tool: &str, content: &str) -> Result<ToolOutput> {
        let dir = self.spill_root.join(&self.session_id);
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let safe_tool: String = tool
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        let path = dir.join(format!("{stamp}-{safe_tool}.txt"));
        let redacted = crate::redact::redact(content);
        crate::util::fsio::write_atomic(&path, redacted.as_bytes())
            .with_context(|| format!("cannot write {}", path.display()))?;
        let preview_len = (self.max_output_bytes / 2).max(2_000);
        let mut preview: String = redacted.chars().take(preview_len).collect();
        preview.push_str(&format!(
            "\n\n... [output was {} bytes; full result saved to {}]",
            content.len(),
            path.display()
        ));
        let mut output = ToolOutput::text(preview);
        output.metadata.bytes = Some(content.len());
        output.metadata.truncated = Some(true);
        output.metadata.spill_path = Some(path.display().to_string());
        Ok(output)
    }

    /// Resolve a path, enforcing the sandbox when enabled. Additional roots
    /// are only honored for agent-managed sessions; the permission engine then
    /// applies `external_directory` policy.
    pub fn resolve(&self, raw: &str) -> Result<PathBuf> {
        if self.allow_external && !self.additional_roots.is_empty() {
            resolve_path_with_roots(
                &self.cwd,
                self.sandbox_root.as_deref(),
                &self.additional_roots,
                raw,
            )
        } else {
            resolve_path(&self.cwd, self.sandbox_root.as_deref(), raw)
        }
    }

    /// Render an absolute path relative to the working directory.
    pub fn display(&self, path: &Path) -> String {
        display_path(&self.cwd, path)
    }
}

#[derive(Debug, Clone)]
pub struct ImageAttachment {
    pub mime: String,
    pub data_base64: String,
}

#[derive(Debug, Clone, Default)]
pub struct SkillActivation {
    pub allowed_tools: Vec<String>,
    pub model: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct OutputMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spill_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// A plan file was submitted for review; stop the turn and open the review
    /// overlay.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_path: Option<String>,
    /// Enter/leave plan mode after this tool result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_exit: Option<bool>,
}

impl OutputMetadata {
    pub fn as_json(&self) -> Value {
        serde_json::json!({
            "exit_code": self.exit_code,
            "bytes": self.bytes,
            "truncated": self.truncated,
            "spill_path": self.spill_path,
            "duration_ms": self.duration_ms,
            "plan_path": self.plan_path,
            "plan_exit": self.plan_exit,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub content: String,
    /// Unified diff produced by a mutating tool, for the Phase 3 diff pane.
    pub diff: Option<String>,
    pub attachments: Vec<ImageAttachment>,
    /// One-turn skill activation (tool allowlist/model override).
    pub activation: Option<SkillActivation>,
    /// Structured machine-readable details for `run --output-format json`.
    pub metadata: OutputMetadata,
}

impl ToolOutput {
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            diff: None,
            attachments: Vec::new(),
            activation: None,
            metadata: OutputMetadata::default(),
        }
    }

    pub fn with_diff(mut self, diff: impl Into<String>) -> Self {
        self.diff = Some(diff.into());
        self
    }

    pub fn with_image(mut self, image: ImageAttachment) -> Self {
        self.attachments.push(image);
        self
    }

    pub fn with_activation(mut self, activation: SkillActivation) -> Self {
        self.activation = Some(activation);
        self
    }

    pub fn with_exit_code(mut self, code: i64) -> Self {
        self.metadata.exit_code = Some(code);
        self
    }

    pub fn with_truncated(mut self, truncated: bool) -> Self {
        self.metadata.truncated = Some(truncated);
        self
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn schema(&self) -> Value;
    /// Tools that don't mutate the workspace. Used by the Phase 2 approval gate.
    fn read_only(&self) -> bool {
        false
    }
    /// True when the tool can change files or system state.
    fn mutates(&self) -> bool {
        !self.read_only()
    }
    /// True when concurrent invocation is safe (independent reads, no
    /// prompts, no shared mutable state).
    fn concurrency_safe(&self) -> bool {
        self.read_only()
    }
    /// Coarse grouping for docs, config, and result schemas.
    fn category(&self) -> ToolCategory {
        category_for(self.name())
    }
    /// Optional usage examples shown in generated tool docs.
    fn examples(&self) -> &'static [&'static str] {
        &[]
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCategory {
    Filesystem,
    Search,
    Shell,
    Git,
    Web,
    Diagnostics,
    Agent,
    Other,
}

impl ToolCategory {
    pub fn label(self) -> &'static str {
        match self {
            ToolCategory::Filesystem => "filesystem",
            ToolCategory::Search => "search",
            ToolCategory::Shell => "shell",
            ToolCategory::Git => "git",
            ToolCategory::Web => "web",
            ToolCategory::Diagnostics => "diagnostics",
            ToolCategory::Agent => "agent",
            ToolCategory::Other => "other",
        }
    }
}

fn category_for(name: &str) -> ToolCategory {
    match name {
        "read_file"
        | "write_file"
        | "edit_file"
        | "multi_edit"
        | "apply_patch"
        | "list_dir"
        | "read_media"
        | "replace_symbol"
        | "insert_after_symbol" => ToolCategory::Filesystem,
        "grep" | "glob" | "retrieve" => ToolCategory::Search,
        "run_shell" | "process_output" | "process_stop" | "test_runner" => ToolCategory::Shell,
        "git_status" | "git_diff" | "git_log" | "git_show" | "git_blame" | "git_commit"
        | "git_branch" | "git_pr" => ToolCategory::Git,
        "web_fetch" | "web_search" => ToolCategory::Web,
        "lsp_diagnostics"
        | "lsp_definition"
        | "lsp_references"
        | "lsp_document_symbols"
        | "lsp_workspace_symbols"
        | "lsp_rename" => ToolCategory::Diagnostics,
        "task" | "task_dag" | "skill" | "ask_user" | "todo_write" | "todo_read" => {
            ToolCategory::Agent
        }
        _ => ToolCategory::Other,
    }
}

/// All tools available to the agent.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: BTreeMap<&'static str, Arc<dyn Tool>>,
}

/// Tools exposed to unknown/self-hosted models. Twelve entries is deliberate:
/// small models choose more reliably from a short list.
pub const CORE_TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "edit_file",
    "apply_patch",
    "list_dir",
    "grep",
    "glob",
    "run_shell",
    "test_runner",
    "todo_write",
    "repo_map",
    "replace_symbol",
    "retrieve",
    "ask_user",
];

/// The smallest set, for local runtimes with small context windows.
pub const LOCAL_TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "edit_file",
    "apply_patch",
    "list_dir",
    "grep",
    "glob",
    "run_shell",
    "test_runner",
    "todo_write",
    "repo_map",
    "replace_symbol",
];

/// Read cap for local profiles (lines per `read_file`).
pub const LOCAL_MAX_READ_LINES: usize = 400;
/// Output cap for local profiles (bytes per tool result).
pub const LOCAL_MAX_OUTPUT_BYTES: usize = 16_000;

impl ToolRegistry {
    /// Restrict the registry to the tool set for `profile`.
    pub fn for_profile(&self, profile: ModelProfile) -> Self {
        match profile {
            ModelProfile::Core => self.restrict(CORE_TOOLS),
            ModelProfile::Local => self.restrict(LOCAL_TOOLS),
            // `Auto` is resolved before this point; treat an unresolved value
            // as unrestricted rather than silently hiding tools.
            ModelProfile::Auto | ModelProfile::Full => self.clone(),
        }
    }

    fn restrict(&self, allowed: &[&str]) -> Self {
        let tools = self
            .tools
            .iter()
            .filter(|(name, _)| allowed.contains(name))
            .map(|(name, tool)| (*name, Arc::clone(tool)))
            .collect();
        Self { tools }
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Registry with every built-in tool.
    #[cfg(test)]
    pub fn with_defaults() -> Self {
        Self::for_config(&crate::config::Config::default())
    }

    /// Registry honoring config-gated tools (`web_search`, `lsp_diagnostics`).
    pub fn for_config(config: &crate::config::Config) -> Self {
        let cwd = std::env::current_dir().unwrap_or_default();
        Self::for_config_at(config, &cwd)
    }

    /// Registry with plugins loaded from `cwd/.palicode/plugins`.
    pub fn for_config_at(config: &crate::config::Config, cwd: &std::path::Path) -> Self {
        let mut registry = Self::default();
        registry.register(batch::BatchTool);
        #[cfg(feature = "code-mode")]
        registry.register(code_mode::ExecuteTool);
        registry.register(fs::ReadFile);
        registry.register(fs::WriteFile);
        registry.register(fs::EditFile);
        registry.register(fs::MultiEdit);
        registry.register(fs::ApplyPatch);
        registry.register(fs::ListDir);
        registry.register(media::ReadMedia);
        registry.register(ask::AskUserTool);
        registry.register(shell::RunShell);
        registry.register(test::TestRunner);
        registry.register(background::ProcessOutputTool);
        registry.register(background::ProcessStopTool);
        registry.register(search::Grep);
        registry.register(search::Glob);
        registry.register(git::GitStatus);
        registry.register(git::GitDiff);
        registry.register(git::GitLog);
        registry.register(git::GitShow);
        registry.register(git::GitBlame);
        registry.register(git::GitCommit);
        registry.register(git::GitBranch);
        registry.register(git::GitPr);
        registry.register(web::WebFetch);
        if config.web.search.enabled {
            registry.register(web::WebSearch);
        }
        if config.lsp.is_enabled() {
            registry.register(lsp::LspDiagnostics);
            registry.register(lsp::LspDefinition);
            registry.register(lsp::LspReferences);
            registry.register(lsp::LspDocumentSymbols);
            registry.register(lsp::LspWorkspaceSymbols);
            registry.register(lsp::LspRename);
        }
        if !config.mcp.servers.is_empty() {
            registry.register(mcp::ListMcpResources);
            registry.register(mcp::ReadMcpResource);
            registry.register(mcp::ListMcpTools);
            registry.register(mcp::CallMcpTool);
            registry.register(mcp::ListMcpPrompts);
            registry.register(mcp::GetMcpPrompt);
        }
        registry.register(crate::skills::SkillTool);
        registry.register(plan::SubmitPlanTool);
        registry.register(task::TaskTool);
        registry.register(task::TaskDagTool);
        registry.register(subagent_tools::ListSubagentsTool);
        registry.register(subagent_tools::SendSubagentMessageTool);
        registry.register(subagent_tools::WaitSubagentTool);
        registry.register(subagent_tools::KillSubagentTool);
        registry.register(todo::TodoWrite);
        registry.register(todo::TodoRead);
        registry.register(repo_map::RepoMapTool);
        registry.register(retrieve::Retrieve);
        registry.register(symbol_edit::ReplaceSymbol);
        registry.register(symbol_edit::InsertAfterSymbol);
        let plugins = crate::plugins::PluginRegistry::load(cwd, config.project_trusted);
        for runtime in plugins.runtimes() {
            for spec in runtime.tools().to_vec() {
                registry.register(crate::plugins::PluginTool::new(runtime.clone(), spec));
            }
        }
        // Per-tool disable switches remove the tool from the registry.
        registry.tools.retain(|name, _| {
            config
                .tools
                .overrides
                .get(*name)
                .and_then(|over| over.enabled)
                .unwrap_or(true)
        });
        registry
    }

    /// Read-only subset for subagents: no mutations, no recursive `task`.
    pub fn for_subagent(&self) -> Self {
        let tools = self
            .tools
            .iter()
            .filter(|(name, tool)| **name != "task" && **name != "task_dag" && tool.read_only())
            .map(|(name, tool)| (*name, Arc::clone(tool)))
            .collect();
        Self { tools }
    }

    /// The toolset a delegated run would receive, mirroring the resolution in
    /// `SessionSubagentRunner`: per-run allowlist, then the definition's
    /// allowlist (empty means the read-only default set), then deny and
    /// capability narrowing. Used both when the child actually spawns and
    /// when the permission engine decides whether a delegation may proceed.
    pub fn resolve_subagent_tools(
        &self,
        allowed_tools: &[String],
        definition: Option<&crate::agents::AgentDefinition>,
    ) -> Self {
        let mut tools = if !allowed_tools.is_empty() {
            self.subset(allowed_tools)
        } else if let Some(definition) = definition {
            if definition.tools.is_empty() {
                self.for_subagent()
            } else {
                self.subset(&definition.tools)
            }
        } else {
            self.for_subagent()
        };
        if let Some(definition) = definition {
            if !definition.deny.is_empty() {
                tools = tools.without(&definition.deny);
            }
            if definition.capability != crate::agents::AgentCapability::All {
                tools = tools.subset_names(crate::agent::capability_tools(definition.capability));
            }
        }
        tools
    }

    /// Registry restricted to an explicit tool allowlist. Unknown names are
    /// ignored so an agent definition cannot register arbitrary behavior.
    pub fn subset_names(&self, names: &[&str]) -> Self {
        let owned: Vec<String> = names.iter().map(|name| (*name).to_string()).collect();
        self.subset(&owned)
    }

    pub fn subset(&self, names: &[String]) -> Self {
        let wanted: std::collections::HashSet<String> = names
            .iter()
            .map(|name| {
                let base = name.split('(').next().unwrap_or(name).trim();
                match base.to_ascii_lowercase().as_str() {
                    "bash" | "shell" => "run_shell".to_string(),
                    "read" => "read_file".to_string(),
                    "write" => "write_file".to_string(),
                    "edit" => "edit_file".to_string(),
                    "multiedit" => "multi_edit".to_string(),
                    "patch" => "apply_patch".to_string(),
                    "webfetch" => "web_fetch".to_string(),
                    other => other.to_string(),
                }
            })
            .collect();
        if wanted.contains("*") {
            return self.clone();
        }
        let tools = self
            .tools
            .iter()
            .filter(|(name, _)| wanted.contains(**name))
            .map(|(name, tool)| (*name, Arc::clone(tool)))
            .collect();
        Self { tools }
    }

    /// Remove explicitly disallowed tools.
    pub fn without(&self, names: &[String]) -> Self {
        let denied: std::collections::HashSet<String> = names
            .iter()
            .map(|name| {
                let base = name.split('(').next().unwrap_or(name).trim();
                match base.to_ascii_lowercase().as_str() {
                    "bash" | "shell" => "run_shell".to_string(),
                    "read" => "read_file".to_string(),
                    "write" => "write_file".to_string(),
                    "edit" => "edit_file".to_string(),
                    other => other.to_string(),
                }
            })
            .collect();
        let tools = self
            .tools
            .iter()
            .filter(|(name, _)| !denied.contains(**name))
            .map(|(name, tool)| (*name, Arc::clone(tool)))
            .collect();
        Self { tools }
    }

    pub fn register<T: Tool + 'static>(&mut self, tool: T) {
        self.tools.insert(tool.name(), Arc::new(tool));
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.tools.keys().copied().collect()
    }

    async fn execute_batch(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let calls = args
            .get("calls")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("batch requires a `calls` array"))?;
        if calls.len() > 20 {
            bail!("batch supports at most 20 calls");
        }
        let parallel = args
            .get("parallel")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let max_concurrency = args
            .get("max_concurrency")
            .and_then(Value::as_u64)
            .unwrap_or(4)
            .clamp(1, 8) as usize;

        #[derive(Clone)]
        struct BatchCall {
            tool: String,
            args: Value,
        }
        let mut prepared = Vec::new();
        for call in calls {
            let tool = call
                .get("tool")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("batch call is missing `tool`"))?
                .to_string();
            if matches!(tool.as_str(), "batch" | "task" | "task_dag") {
                bail!("batch cannot call `{tool}`");
            }
            let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
            if !args.is_object() {
                bail!("batch args for `{tool}` must be an object");
            }
            let spec = self
                .get(&tool)
                .with_context(|| format!("batch references unknown tool `{tool}`"))?;
            if !spec.read_only() {
                bail!("batch only supports read-only tools; `{tool}` can mutate");
            }
            prepared.push(BatchCall { tool, args });
        }

        let mut results: Vec<Value> = Vec::new();
        if parallel {
            for chunk in prepared.chunks(max_concurrency) {
                let futures = chunk.iter().map(|call| async {
                    let result = self
                        .execute_single(&call.tool, call.args.clone(), ctx)
                        .await;
                    batch_result(&call.tool, result)
                });
                let mut chunk_results = futures_util::future::join_all(futures).await;
                results.append(&mut chunk_results);
            }
        } else {
            for call in &prepared {
                let result = self
                    .execute_single(&call.tool, call.args.clone(), ctx)
                    .await;
                results.push(batch_result(&call.tool, result));
            }
        }
        Ok(ToolOutput::text(serde_json::to_string_pretty(
            &json!({ "results": results }),
        )?))
    }

    pub fn specs(&self) -> Vec<crate::provider::ToolSpec> {
        self.tools
            .values()
            .map(|tool| {
                crate::provider::ToolSpec::new(tool.name(), tool.description(), tool.schema())
            })
            .collect()
    }

    pub async fn execute(&self, name: &str, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        if name == "batch" {
            return self.execute_batch(args, ctx).await;
        }
        self.execute_single(name, args, ctx).await
    }

    async fn execute_single(
        &self,
        name: &str,
        args: Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput> {
        let tool = self
            .get(name)
            .with_context(|| format!("unknown tool '{name}'"))?;
        if !args.is_object() {
            bail!("arguments for tool '{name}' must be a JSON object");
        }

        debug!(
            tool = name,
            args = %crate::redact::redact(&crate::util::text::one_line(&args.to_string(), 300)),
            "tool start"
        );
        let format_args = args.clone();
        let started = Instant::now();
        let over = ctx.tool_overrides.get(name);
        let mut result = match over.and_then(|over| over.timeout_secs) {
            Some(seconds) => {
                let limit = Duration::from_secs(seconds.max(1));
                match tokio::time::timeout(limit, tool.execute(args, ctx)).await {
                    Ok(result) => result,
                    Err(_) => Err(anyhow::anyhow!(
                        "tool '{name}' timed out after {}s (tools.overrides.{name}.timeout_secs)",
                        limit.as_secs()
                    )),
                }
            }
            None => tool.execute(args, ctx).await,
        };
        let max_output = over
            .and_then(|over| over.output_cap_bytes)
            .unwrap_or(ctx.max_output_bytes);
        if result.is_ok() {
            let warnings = run_formatters(name, &format_args, ctx).await;
            if !warnings.is_empty()
                && let Ok(output) = &mut result
            {
                for warning in warnings {
                    output.content.push_str("\n[formatter] ");
                    output.content.push_str(&warning);
                }
            }
        }
        if let Ok(output) = &result
            && output.content.len() > max_output
            && output.attachments.is_empty()
        {
            match ctx.spill_output(name, &output.content) {
                Ok(spilled) => {
                    let mut spilled = spilled;
                    spilled.diff = output.diff.clone();
                    spilled.attachments = output.attachments.clone();
                    spilled.activation = output.activation.clone();
                    result = Ok(spilled);
                }
                Err(err) => {
                    warn!(tool = name, error = %err, "cannot spill large tool output");
                }
            }
        }
        let elapsed = started.elapsed();
        if let Ok(output) = &mut result {
            output.metadata.bytes.get_or_insert(output.content.len());
            output.metadata.duration_ms =
                Some(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
        }

        match &result {
            Ok(output) => debug!(
                tool = name,
                ms = elapsed.as_millis(),
                bytes = output.content.len(),
                "tool ok"
            ),
            Err(err) => debug!(
                tool = name,
                ms = elapsed.as_millis(),
                error = %err,
                "tool failed"
            ),
        }
        result
    }
}

// -- argument helpers -------------------------------------------------------

/// Run configured formatters for files changed by `tool`. Returns warnings for
/// failed formatters; successful runs are silent.
async fn run_formatters(tool: &str, args: &Value, ctx: &ToolContext) -> Vec<String> {
    let config = &ctx.formatters;
    if !config.enabled {
        return Vec::new();
    }
    let paths = match tool {
        "edit_file" | "write_file" | "multi_edit" => args
            .get("path")
            .and_then(Value::as_str)
            .and_then(|path| ctx.resolve(path).ok())
            .into_iter()
            .collect::<Vec<_>>(),
        "apply_patch" => {
            let Some(patch) = args.get("patch").and_then(Value::as_str) else {
                return Vec::new();
            };
            match crate::tools::patch::parse_unified_patch(patch) {
                Ok(files) => files
                    .into_iter()
                    .filter_map(|file| file.new_path)
                    .filter_map(|path| ctx.resolve(&path).ok())
                    .collect(),
                Err(_) => Vec::new(),
            }
        }
        _ => return Vec::new(),
    };

    let mut warnings = Vec::new();
    for path in paths {
        let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else {
            continue;
        };
        let mut rules: Vec<crate::config::FormatterRule> = config
            .rules
            .iter()
            .filter(|rule| {
                rule.extensions
                    .iter()
                    .any(|ext| ext.trim_start_matches('.').eq_ignore_ascii_case(extension))
            })
            .cloned()
            .collect();
        if rules.is_empty() && config.rules.is_empty() {
            rules = builtin_formatter_rules(extension, ctx);
        }
        let mut file_warnings = Vec::new();
        let mut succeeded = false;
        for rule in &rules {
            let quoted = shell_quote(&path.display().to_string());
            let script = if rule.command.contains("{file}") {
                rule.command.replace("{file}", &quoted)
            } else {
                format!("{} {}", rule.command.trim(), quoted)
            };
            let mut command = tokio::process::Command::new(&ctx.shell);
            command
                .arg("-c")
                .arg(&script)
                .current_dir(&ctx.cwd)
                .kill_on_drop(true);
            let timeout = Duration::from_secs(
                rule.timeout_secs
                    .unwrap_or(config.timeout_secs)
                    .clamp(1, 600),
            );
            match tokio::time::timeout(timeout, command.output()).await {
                Ok(Ok(output)) if output.status.success() => {
                    succeeded = true;
                    break;
                }
                Ok(Ok(output)) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    file_warnings.push(format!(
                        "{} failed for {}: {}",
                        rule.command,
                        path.display(),
                        stderr.trim().chars().take(300).collect::<String>()
                    ));
                }
                Ok(Err(err)) => file_warnings.push(format!(
                    "{} could not run for {}: {err}",
                    rule.command,
                    path.display()
                )),
                Err(_) => file_warnings.push(format!(
                    "{} timed out after {}s for {}",
                    rule.command,
                    timeout.as_secs(),
                    path.display()
                )),
            }
        }
        if !succeeded {
            warnings.extend(file_warnings);
        }
    }
    warnings
}

/// Built-in formatter presets, tried in order. The first success wins. The
/// local `node_modules/.bin` copy is preferred for JS/TS tooling.
fn builtin_formatter_rules(
    extension: &str,
    ctx: &ToolContext,
) -> Vec<crate::config::FormatterRule> {
    let extension = extension.trim_start_matches('.').to_ascii_lowercase();
    let prettier = local_or_path(&ctx.cwd, "prettier");
    let biome = local_or_path(&ctx.cwd, "biome");
    let commands: Vec<&str> = match extension.as_str() {
        "rs" => vec!["rustfmt --edition 2024 {file}"],
        "go" => vec!["gofmt -w {file}"],
        "py" => vec!["ruff format {file}", "black {file}"],
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "json" | "css" | "scss" | "less" | "md"
        | "markdown" | "yaml" | "yml" | "html" => {
            vec![prettier.as_str(), biome.as_str()]
        }
        "sh" | "bash" => vec!["shfmt -w {file}"],
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" => vec!["clang-format -i {file}"],
        "kt" | "kts" => vec!["ktlint -F {file}"],
        "tf" | "tfvars" => vec!["terraform fmt {file}"],
        "ex" | "exs" => vec!["mix format {file}"],
        "dart" => vec!["dart format {file}"],
        "lua" => vec!["stylua {file}"],
        _ => Vec::new(),
    };
    commands
        .into_iter()
        .map(|command| crate::config::FormatterRule {
            extensions: vec![extension.clone()],
            command: command.to_string(),
            timeout_secs: None,
        })
        .collect()
}

fn local_or_path(cwd: &Path, tool: &str) -> String {
    let local = cwd.join("node_modules").join(".bin").join(tool);
    if local.is_file() {
        shell_quote(&local.display().to_string())
    } else {
        tool.to_string()
    }
}

fn batch_result(tool: &str, result: Result<ToolOutput>) -> Value {
    match result {
        Ok(output) => json!({
            "tool": tool,
            "ok": true,
            "output": crate::util::text::truncate_middle(&output.content, 8_000),
        }),
        Err(err) => json!({
            "tool": tool,
            "ok": false,
            "error": format!("{err:#}"),
        }),
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Tools that can change the workspace or run processes. A delegation whose
/// resolved toolset includes any of these is treated as mutating by the
/// permission engine and by the default subagent role prompt.
pub fn is_subagent_mutation_tool(name: &str) -> bool {
    matches!(
        name,
        "write_file"
            | "edit_file"
            | "multi_edit"
            | "apply_patch"
            | "replace_symbol"
            | "insert_after_symbol"
            | "run_shell"
            | "test_runner"
            | "lsp_rename"
            | "git_commit"
            | "git_branch"
            | "git_pr"
    )
}

pub fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("missing required string argument '{key}'"))
}

pub fn optional_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

pub fn optional_bool(args: &Value, key: &str, default: bool) -> Result<bool> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(other) => bail!("argument '{key}' must be a boolean, got {other}"),
    }
}

pub fn optional_u64(args: &Value, key: &str) -> Result<Option<u64>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .map(Some)
            .with_context(|| format!("argument '{key}' must be a non-negative integer")),
        Some(other) => bail!("argument '{key}' must be a non-negative integer, got {other}"),
    }
}

pub fn optional_usize(args: &Value, key: &str) -> Result<Option<usize>> {
    Ok(optional_u64(args, key)?.map(|value| value as usize))
}

pub fn schema_object(properties: Value, required: &[&str]) -> Value {
    serde_json::json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_exposes_all_phase_one_tools() {
        let registry = ToolRegistry::with_defaults();
        let names = registry.names();
        for expected in [
            "read_file",
            "write_file",
            "edit_file",
            "apply_patch",
            "list_dir",
            "run_shell",
            "grep",
            "glob",
            "git_status",
            "git_diff",
            "git_log",
            "git_show",
            "git_blame",
            "ask_user",
            "test_runner",
            "task",
            "task_dag",
        ] {
            assert!(names.contains(&expected), "missing tool {expected}");
        }
        assert_eq!(registry.specs().len(), names.len());
        assert!(names.contains(&"web_fetch"));
        assert!(!names.contains(&"web_search"));
    }

    #[test]
    fn profiles_narrow_the_registry() {
        let dir = tempfile::tempdir().unwrap();
        let registry = ToolRegistry::for_config_at(&crate::config::Config::default(), dir.path());
        let full = registry.for_profile(ModelProfile::Full);
        assert_eq!(full.len(), registry.len());

        let core = registry.for_profile(ModelProfile::Core);
        assert!(core.len() <= 14);
        for name in core.names() {
            assert!(CORE_TOOLS.contains(&name), "{name} is not a core tool");
        }

        let local = registry.for_profile(ModelProfile::Local);
        assert!(local.len() <= 12);
        assert_eq!(local.len(), LOCAL_TOOLS.len());
        for name in local.names() {
            assert!(LOCAL_TOOLS.contains(&name), "{name} is not a local tool");
        }
        assert!(local.get("task").is_none());
        assert!(local.get("git_status").is_none());
    }

    #[tokio::test]
    async fn registry_attaches_output_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        let registry = ToolRegistry::with_defaults();
        let output = registry
            .execute("run_shell", serde_json::json!({"command": "exit 4"}), &ctx)
            .await
            .unwrap();
        assert_eq!(output.metadata.exit_code, Some(4));
        assert!(output.metadata.duration_ms.unwrap_or(0) <= 5_000);
        assert!(output.metadata.bytes.unwrap_or(0) > 0);
    }

    #[tokio::test]
    async fn oversized_grep_spills_to_a_session_file() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..40 {
            std::fs::write(
                dir.path().join(format!("file{index}.txt")),
                format!("needle {index} {}\n", "x".repeat(80)),
            )
            .unwrap();
        }
        let mut ctx = ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        ctx.max_output_bytes = 400;
        ctx.session_id = "spill-test".to_string();
        ctx.spill_root = dir.path().join("spill");
        let registry = ToolRegistry::with_defaults();
        let output = registry
            .execute(
                "grep",
                serde_json::json!({"pattern": "needle", "max_results": 100}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(output.content.contains("full result saved to"));
        let spill_dir = ctx.spill_root.join("spill-test");
        let entries: Vec<_> = std::fs::read_dir(&spill_dir).unwrap().flatten().collect();
        assert_eq!(entries.len(), 1);
        let saved = std::fs::read_to_string(entries[0].path()).unwrap();
        assert!(saved.contains("needle 39"));
    }

    #[test]
    fn subset_honors_agent_tool_allowlists() {
        let registry = ToolRegistry::with_defaults();
        let subset = registry.subset(&["read_file".to_string(), "Bash".to_string()]);
        assert!(subset.get("read_file").is_some());
        assert!(subset.get("run_shell").is_some());
        assert!(subset.get("write_file").is_none());
        assert!(subset.get("task").is_none());
    }

    #[test]
    fn subagent_registry_is_read_only_and_not_recursive() {
        let registry = ToolRegistry::with_defaults();
        let subagent = registry.for_subagent();
        assert!(subagent.get("read_file").is_some());
        assert!(subagent.get("grep").is_some());
        assert!(subagent.get("write_file").is_none());
        assert!(subagent.get("run_shell").is_none());
        assert!(subagent.get("task").is_none());
        assert!(subagent.get("task_dag").is_none());
    }

    #[test]
    fn argument_helpers_validate_types() {
        let args = serde_json::json!({"n": 5, "flag": true});
        assert_eq!(optional_u64(&args, "n").unwrap(), Some(5));
        assert!(optional_bool(&args, "flag", false).unwrap());
        assert!(required_str(&args, "missing").is_err());

        let bad = serde_json::json!({"n": -1});
        assert!(optional_u64(&bad, "n").is_err());
    }

    #[test]
    fn trait_categories_and_safety_flags() {
        let registry = ToolRegistry::with_defaults();
        let grep = registry.get("grep").unwrap();
        assert!(grep.read_only());
        assert!(grep.concurrency_safe());
        assert!(!grep.mutates());
        assert_eq!(grep.category(), ToolCategory::Search);

        let write = registry.get("write_file").unwrap();
        assert!(write.mutates());
        assert!(!write.concurrency_safe());
        assert_eq!(write.category(), ToolCategory::Filesystem);
        assert_eq!(write.examples(), &[] as &[&str]);
    }

    #[tokio::test]
    async fn per_tool_overrides_disable_and_cap_output() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.tools.overrides.insert(
            "grep".to_string(),
            crate::config::ToolOverride {
                enabled: Some(false),
                ..Default::default()
            },
        );
        config.tools.overrides.insert(
            "glob".to_string(),
            crate::config::ToolOverride {
                output_cap_bytes: Some(80),
                ..Default::default()
            },
        );
        config.tools.overrides.insert(
            "run_shell".to_string(),
            crate::config::ToolOverride {
                timeout_secs: Some(1),
                ..Default::default()
            },
        );

        let registry = ToolRegistry::for_config(&config);
        assert!(
            registry.get("grep").is_none(),
            "disabled tool still registered"
        );
        assert!(registry.get("glob").is_some());

        let mut ctx =
            ToolContext::from_config(dir.path(), &crate::config::ToolsConfig::default()).unwrap();
        ctx.tool_overrides = config.tools.overrides.clone();
        ctx.spill_root = dir.path().join("spill");
        ctx.session_id = "cap-test".to_string();
        for index in 0..30 {
            std::fs::write(dir.path().join(format!("f{index}.txt")), "x\n").unwrap();
        }

        let capped = registry
            .execute(
                "glob",
                serde_json::json!({"pattern": "**/*.txt", "limit": 30}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(capped.metadata.truncated, Some(true));
        assert!(capped.metadata.spill_path.is_some());

        let timed = registry
            .execute("run_shell", serde_json::json!({"command": "sleep 5"}), &ctx)
            .await;
        let err = timed.unwrap_err().to_string();
        assert!(err.contains("timed out"), "got: {err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_configured_formatter_after_edit() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.tools.formatters = crate::config::FormattersConfig {
            enabled: true,
            timeout_secs: 5,
            rules: vec![crate::config::FormatterRule {
                extensions: vec!["txt".to_string()],
                command: "printf 'formatted' > {file}".to_string(),
                timeout_secs: None,
            }],
        };
        let registry = ToolRegistry::for_config(&config);
        let ctx = ToolContext::from_config(dir.path(), &config.tools).unwrap();
        registry
            .execute(
                "write_file",
                serde_json::json!({"path": "a.txt", "content": "original"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "formatted"
        );
    }
    #[tokio::test]
    async fn batch_runs_read_only_calls_and_rejects_mutations() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha").unwrap();
        std::fs::write(dir.path().join("b.txt"), "beta").unwrap();
        let config = crate::config::Config::default();
        let registry = ToolRegistry::for_config(&config);
        let ctx = ToolContext::from_config(dir.path(), &config.tools).unwrap();
        let output = registry
            .execute(
                "batch",
                serde_json::json!({
                    "calls": [
                        {"tool": "read_file", "args": {"path": "a.txt"}},
                        {"tool": "read_file", "args": {"path": "b.txt"}}
                    ],
                    "parallel": true
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(output.content.contains("alpha"));
        assert!(output.content.contains("beta"));

        let error = registry
            .execute(
                "batch",
                serde_json::json!({
                    "calls": [{"tool": "write_file", "args": {"path": "c.txt", "content": "x"}}]
                }),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("read-only"));
    }

    #[test]
    fn builtin_formatter_presets_cover_common_languages() {
        let dir = tempfile::tempdir().unwrap();
        let ctx =
            ToolContext::from_config(dir.path(), &crate::config::ToolsConfig::default()).unwrap();
        let rust = builtin_formatter_rules("rs", &ctx);
        assert_eq!(rust.len(), 1);
        assert!(rust[0].command.contains("rustfmt"));
        let python = builtin_formatter_rules("py", &ctx);
        assert_eq!(python.len(), 2);
        assert!(python[0].command.contains("ruff"));
        assert!(builtin_formatter_rules("unknown", &ctx).is_empty());
    }

    #[test]
    fn progress_reporter_streams_a_throttled_tail() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let reporter = ProgressReporter::new(tx, "call-1");
        reporter.report(OutputStream::Stdout, "one\ntwo\n");
        let first = rx.try_recv().expect("first report");
        assert_eq!(first.tool_id, "call-1");
        assert!(first.tail.contains("one"));
        assert!(first.tail.contains("two"));
        reporter.report(OutputStream::Stderr, "boom\n");
        assert!(rx.try_recv().is_err(), "reports are throttled");
    }

    #[test]
    fn strip_ansi_removes_escape_sequences() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(strip_ansi("a\x1b]0;title\x07b"), "ab");
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn shell_streams_progress_through_the_context_reporter() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::config::Config::default();
        let registry = ToolRegistry::for_config(&config);
        let mut ctx = ToolContext::from_config(dir.path(), &config.tools).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.progress_tx = Some(tx);
        let mut call_ctx = ctx.clone();
        call_ctx.progress = Some(Arc::new(ProgressReporter::new(
            call_ctx.progress_tx.clone().unwrap(),
            "call-9",
        )));
        registry
            .execute(
                "run_shell",
                serde_json::json!({"command": "echo first; sleep 0.2; echo second"}),
                &call_ctx,
            )
            .await
            .unwrap();
        let mut tails = Vec::new();
        while let Ok(progress) = rx.try_recv() {
            tails.push(progress.tail);
        }
        assert!(
            tails.iter().any(|tail| tail.contains("first")),
            "no live tail: {tails:?}"
        );
    }
}
