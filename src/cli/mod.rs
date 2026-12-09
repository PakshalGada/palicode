//! CLI entry point and command dispatch.

mod adr;
mod agents;
mod architecture;
mod bench;
mod doctor;
mod forge;
mod health;
mod index;
mod init;
mod input;
mod maintenance;
mod perf;
mod policy;
mod print;
mod record;
pub(crate) mod release;
mod schema;
mod search;
mod semantic;
mod session;
mod skill;
mod stats;
mod worktree;

use crate::config::{ApprovalMode, Config};
use crate::provider;
use crate::share::ShareFormat;
use crate::tools::{ToolContext, ToolRegistry};
use anyhow::{Context, Result, bail};
use clap::{ArgAction, Parser, Subcommand, ValueEnum};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Text,
    Json,
    StreamJson,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum InputFormat {
    Text,
    StreamJson,
}

/// Minimal, shortcut-driven coding agent.
#[derive(Debug, Parser)]
#[command(name = "palicode", version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Config file path (default: ~/.config/palicode/config.toml)
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Working directory / sandbox root
    #[arg(long, global = true, value_name = "DIR")]
    cwd: Option<PathBuf>,

    /// Provider name (opencode, ollama, ...)
    #[arg(long, global = true, value_name = "NAME")]
    provider: Option<String>,

    /// Model override
    #[arg(long, global = true, value_name = "MODEL")]
    model: Option<String>,

    /// Primary agent name (build, plan, or a .palicode/agents/*.md file)
    #[arg(long, global = true, value_name = "NAME")]
    agent: Option<String>,

    /// Approval mode: suggest | auto-edit | full-auto | plan | dont-ask | bypass-permissions
    #[arg(long, global = true, value_name = "MODE", value_parser = parse_approval_mode)]
    mode: Option<ApprovalMode>,

    /// Reasoning effort: low | medium | high | xhigh | max
    #[arg(long, global = true, value_name = "LEVEL", value_parser = parse_effort_arg)]
    effort: Option<String>,

    /// Auto-approve mutating tools (equivalent to --mode full-auto)
    #[arg(long, global = true)]
    yes: bool,

    /// Increase log verbosity (-v = debug, -vv = trace)
    #[arg(short = 'v', long, global = true, action = ArgAction::Count)]
    verbose: u8,
}

#[derive(Debug, Subcommand)]
enum McpAction {
    /// Serve palicode tools over MCP stdio
    Serve {
        /// Expose mutating tools as well as read-only tools
        #[arg(long)]
        full: bool,
    },
}

#[derive(Debug, Subcommand)]
enum CiAction {
    /// Fix a failing run
    Fix {
        /// GitHub Actions run id
        #[arg(long, value_name = "ID")]
        run: Option<String>,
        /// CI log file (default: stdin)
        #[arg(long, value_name = "FILE")]
        log: Option<PathBuf>,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Launch the TUI, or attach to a remote palicode serve URL
    Tui {
        /// Attach to a remote `palicode serve` URL (opens the remote session dashboard)
        #[arg(long, value_name = "URL")]
        server: Option<String>,
        /// Remote bearer token (defaults to $PALICODE_SERVER_TOKEN)
        #[arg(long, value_name = "TOKEN")]
        token: Option<String>,
        /// Remote session id to select on attach
        #[arg(long, value_name = "ID")]
        session: Option<String>,
    },
    /// Multi-session dashboard with background sessions and queued prompts
    Dashboard {
        /// Resume an existing durable session in the dashboard
        #[arg(long, value_name = "ID")]
        resume: Option<String>,
        /// Attach to a remote `palicode serve` URL
        #[arg(long, value_name = "URL")]
        server: Option<String>,
        /// Remote bearer token (defaults to $PALICODE_SERVER_TOKEN)
        #[arg(long, value_name = "TOKEN")]
        token: Option<String>,
        /// Remote session id to select on attach
        #[arg(long, value_name = "ID")]
        session: Option<String>,
    },
    /// Resume a durable session in the TUI (latest interrupted by default)
    Resume {
        /// Session ID from `palicode sessions`
        id: Option<String>,
    },
    /// List durable sessions, or fork/share one
    Sessions {
        #[command(subcommand)]
        action: Option<SessionsAction>,
    },
    /// Import a Claude, OpenCode, or Codex session
    Import {
        /// External transcript format
        #[arg(long = "from", value_enum)]
        source: crate::import::ImportSource,
        /// JSONL transcript, directory, OpenCode database, or JSON export
        #[arg(value_name = "PATH")]
        path: PathBuf,
        /// Override the imported session title
        #[arg(long, value_name = "TITLE")]
        title: Option<String>,
        /// OpenCode session id (defaults to the most recently updated)
        #[arg(long, value_name = "ID")]
        session: Option<String>,
        /// Print imported session metadata as JSON
        #[arg(long)]
        json: bool,
    },
    /// Search sessions, symbols, or code in this project
    Search {
        /// Text to search for
        #[arg(
            value_name = "QUERY",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        query: Vec<String>,
        /// Print JSON
        #[arg(long)]
        json: bool,
        /// Maximum hits. Default 50.
        #[arg(long, value_name = "N", default_value_t = 50)]
        limit: usize,
        /// session | symbol | code | all
        #[arg(long, value_enum, default_value_t = search::SearchKind::Session)]
        kind: search::SearchKind,
    },
    /// Build or query the repo map (requires the palicode-index binary)
    Index {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run a deterministic source codemod (requires palicode-index)
    Codemod {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run the Agent Client Protocol adapter over stdio (Zed, Neovim)
    Acp,
    /// Run the local HTTP API for editors, scripts, and SDKs
    Serve {
        /// Bind host
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Bind port (0 chooses a free port)
        #[arg(long, default_value_t = 8787)]
        port: u16,
        /// Bearer token. Defaults to $PALICODE_SERVER_TOKEN or a random token.
        #[arg(long, value_name = "TOKEN")]
        token: Option<String>,
    },
    /// Start the server and open the browser dashboard with a paired token
    Pair {
        /// Bind host
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Bind port (0 chooses a free port)
        #[arg(long, default_value_t = 8787)]
        port: u16,
        /// Bearer token. Defaults to $PALICODE_SERVER_TOKEN or a random token.
        #[arg(long, value_name = "TOKEN")]
        token: Option<String>,
    },
    /// Interactive REPL with tools
    Repl,
    /// Run one prompt headlessly and exit
    Run {
        /// text | json | stream-json (NDJSON events)
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        output_format: OutputFormat,
        /// text | stream-json (drive multiple turns from NDJSON stdin)
        #[arg(long, value_enum, default_value_t = InputFormat::Text)]
        input_format: InputFormat,
        /// Include token-level text deltas in stream-json output
        #[arg(long)]
        include_partial_messages: bool,
        /// Tools pre-approved for this run (comma-separated or repeated)
        #[arg(long, value_delimiter = ',', value_name = "TOOLS")]
        allowed_tools: Vec<String>,
        /// Tools removed from this run
        #[arg(long, value_delimiter = ',', value_name = "TOOLS")]
        disallowed_tools: Vec<String>,
        /// Only expose these tools
        #[arg(long, value_delimiter = ',', value_name = "TOOLS")]
        tools: Vec<String>,
        /// Replace the system prompt
        #[arg(long, value_name = "TEXT")]
        system_prompt: Option<String>,
        /// Append to the system prompt
        #[arg(long, value_name = "TEXT")]
        append_system_prompt: Option<String>,
        /// Maximum agent steps per prompt
        #[arg(long, value_name = "N")]
        max_turns: Option<usize>,
        /// Stop when estimated spend reaches this USD amount
        #[arg(long, value_name = "USD")]
        max_budget_usd: Option<f64>,
        /// Validate the final answer as JSON against this schema (file or inline JSON)
        #[arg(long, value_name = "SCHEMA")]
        json_schema: Option<String>,
        /// Prompt text. If omitted, stdin is read (when piped).
        #[arg(
            value_name = "PROMPT",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        prompt: Vec<String>,
    },
    /// Run a dependency-aware subagent workflow from a TOML file
    Workflow {
        /// Workflow TOML path
        #[arg(value_name = "PATH")]
        file: PathBuf,
        /// Print the workflow report as JSON
        #[arg(long)]
        json: bool,
        /// Validate the workflow and exit without calling a model
        #[arg(long)]
        check: bool,
    },
    /// List configured providers and their models
    Models {
        /// Fetch and cache context/pricing/capabilities from models.dev
        #[arg(long)]
        refresh: bool,
    },
    /// Print effective permission rules and the approval mode
    Permissions {
        /// Print as JSON
        #[arg(long)]
        json: bool,
    },
    /// Check enterprise managed policy and locks
    Policy {
        #[command(subcommand)]
        action: PolicyAction,
    },
    /// Trust this workspace so `.palicode/` config, rules, and imports load
    Trust {
        /// Remove the trust record instead
        #[arg(long)]
        revoke: bool,
    },
    /// Manage provider OAuth logins and API keys in credentials.toml
    Auth {
        #[command(subcommand)]
        action: AuthCommand,
    },
    /// Manage project plugins in .palicode/plugins
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },
    /// Manage auto-memory candidates
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    /// Print a shell completion script (bash, zsh, fish, powershell)
    Completions {
        #[arg(value_name = "SHELL")]
        shell: String,
    },
    /// Print a man page
    Man,
    /// Diagnose configuration, state, providers, sandbox, and hooks
    Doctor {
        /// Include provider reachability checks
        #[arg(long)]
        offline: bool,
    },
    /// Run a reproducible eval suite (bench/suites/<name>)
    Bench {
        /// Suite name
        #[arg(long, default_value = "smoke")]
        suite: String,
        /// Print results as JSON
        #[arg(long)]
        json: bool,
        /// List tasks without running them
        #[arg(long)]
        list: bool,
        /// Validate manifests and fixtures without a model
        #[arg(long)]
        check: bool,
        /// Only run task ids containing this text
        #[arg(long, value_name = "TEXT")]
        filter: Option<String>,
    },
    /// Measure startup and render budgets (headless; used by CI)
    Perf {
        /// Inject this many synthetic transcript lines before rendering
        #[arg(long, value_name = "N", default_value_t = 0)]
        lines: usize,
        /// Number of frames to sample for the frame budget
        #[arg(long, value_name = "N", default_value_t = 30)]
        frames: usize,
        /// Print the report as JSON
        #[arg(long)]
        json: bool,
    },
    /// Delete local palicode data (state, caches, transcripts, spill files)
    Purge {
        /// Skip the confirmation prompt
        #[arg(long)]
        yes: bool,
        /// Also remove configuration and credentials
        #[arg(long)]
        all: bool,
    },
    /// Delete sessions/files older than the retention window
    Cleanup {
        /// Override retention days
        #[arg(long)]
        days: Option<u64>,
    },
    /// Check for or install a newer release from GitHub Releases
    Update {
        /// Only check the latest release; do not install
        #[arg(long)]
        check: bool,
    },
    /// List built-in tools
    Tools,
    /// Turn a finished session into a reviewable skill
    Record {
        /// Session id (default: most recent in this project)
        #[arg(long, value_name = "ID")]
        session: Option<String>,
        /// Skill name (default: recorded-<session prefix>)
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Output directory (default: .palicode/skills/<name>)
        #[arg(long, value_name = "DIR")]
        output: Option<PathBuf>,
        /// Replace an existing output directory
        #[arg(long)]
        force: bool,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Serve palicode as an MCP server
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// Review a diff or pull request
    Review {
        /// Pull request number or URL
        #[arg(long, value_name = "PR")]
        pr: Option<String>,
        /// Diff file to review (default: stdin)
        #[arg(long, value_name = "FILE")]
        diff: Option<PathBuf>,
        /// Post the review as a PR comment (requires --pr and --yes or confirmation)
        #[arg(long)]
        comment: bool,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
    /// Implement a GitHub issue on a branch and open a PR
    Issue {
        /// Issue number, URL, or owner/repo#number
        reference: String,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        dry_run: bool,
        /// Commit and push but do not open a PR
        #[arg(long)]
        no_pr: bool,
        #[arg(long, value_name = "BRANCH")]
        branch: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Fix a CI failure from a log or GitHub Actions run
    Ci {
        #[command(subcommand)]
        action: CiAction,
    },
    /// Scaffold a project and write a working project config
    Init {
        /// rust-cli | next-app | python-api | go-service
        #[arg(long, value_enum)]
        template: Option<init::Template>,
        /// Directory to initialize (default: current directory)
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
        /// Overwrite existing scaffold files
        #[arg(long)]
        force: bool,
    },
    /// Architecture decision records
    Adr {
        #[command(subcommand)]
        action: adr::AdrAction,
    },
    /// Render the repo map as a Mermaid architecture graph
    Architecture {
        #[arg(long)]
        json: bool,
    },
    /// Explain a file, module, or the current diff
    Explain {
        /// File or module path
        path: Option<String>,
        /// Explain files changed in the worktree
        #[arg(long)]
        diff: bool,
        #[arg(long)]
        json: bool,
    },
    /// Bump the version, write a changelog, commit, and tag
    Release {
        /// major | minor | patch | none
        #[arg(long, default_value = "patch")]
        bump: String,
        /// Explicit version (overrides --bump)
        #[arg(long, value_name = "X.Y.Z")]
        version: Option<String>,
        /// Show the plan without writing anything
        #[arg(long)]
        dry_run: bool,
        /// Apply the changes, commit, and tag (required for writes)
        #[arg(long)]
        yes: bool,
        /// Push the commit and tag after releasing
        #[arg(long)]
        push: bool,
        /// Prepend the generated section to CHANGELOG.md
        #[arg(long)]
        changelog: bool,
        #[arg(long)]
        json: bool,
    },
    /// Score lint, tests, docs, security, and CI health
    Health {
        #[arg(long)]
        json: bool,
        /// Skip slow test suites
        #[arg(long)]
        quick: bool,
        /// Append the score to .palicode/cache/health.json
        #[arg(long)]
        save: bool,
    },
    /// Show or regenerate the repo conventions profile
    Conventions {
        /// Regenerate .palicode/conventions.md
        #[arg(long)]
        refresh: bool,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Build or query the local semantic index
    Semantic {
        #[command(subcommand)]
        action: semantic::SemanticAction,
    },
    /// Manage reusable skills
    Skill {
        #[command(subcommand)]
        action: skill::SkillAction,
    },
    /// List built-in and custom agents
    Agents {
        /// Print as JSON
        #[arg(long)]
        json: bool,
    },
    /// Inspect or apply subagent worktrees
    Worktree {
        #[command(subcommand)]
        action: WorktreeAction,
    },
    /// Show local usage, cost, and tool reliability
    Stats {
        /// Window in days (default 7)
        #[arg(long, value_name = "N", default_value_t = 7)]
        days: u64,
        /// Include every project
        #[arg(long)]
        all: bool,
        /// Project directory to report on (default: current directory)
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// Print JSON
        #[arg(long)]
        json: bool,
        /// Include models and tools
        #[arg(long)]
        full: bool,
        /// Include the per-model table
        #[arg(long)]
        models: bool,
        /// Include the per-tool table
        #[arg(long)]
        tools: bool,
        /// Include cost details
        #[arg(long)]
        cost: bool,
    },
    /// Print the effective config, or write an example config
    Config {
        /// Write the commented example config to the config path
        #[arg(long)]
        init: bool,
        /// Overwrite an existing config when used with --init
        #[arg(long)]
        force: bool,
        /// Print the effective config after initializing
        #[arg(long)]
        show: bool,
    },
    /// List built-in themes, or set the current theme
    Theme {
        #[command(subcommand)]
        action: ThemeAction,
    },
}

#[derive(Debug, Subcommand)]
enum ThemeAction {
    /// List built-in themes and the current choice
    List,
    /// Set `[general] theme` in the config file
    Set {
        /// Theme name from `palicode theme list`
        name: String,
    },
}

#[derive(Debug, Subcommand)]
enum SessionsAction {
    /// List sessions in this project
    List,
    /// Copy a session's history into a new session
    Fork {
        /// Source session id from `palicode sessions`
        id: String,
        /// Title for the new session
        #[arg(long, value_name = "TITLE")]
        title: Option<String>,
    },
    /// Export a session as Markdown or JSON
    Share {
        /// Session id from `palicode sessions`
        id: String,
        /// Output format
        #[arg(long, value_enum, default_value_t = ShareFormat::Markdown)]
        format: ShareFormat,
        /// Write to a file instead of stdout
        #[arg(long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum MemoryAction {
    /// List pending auto-memory candidates
    List {
        /// Print JSON
        #[arg(long)]
        json: bool,
        /// Include merged/dismissed candidates
        #[arg(long)]
        all: bool,
    },
    /// Merge pending candidates into PALICODE.md
    Merge {
        /// Candidate id, or `all` (default)
        id: Option<String>,
    },
    /// Dismiss pending candidates
    Dismiss {
        /// Candidate id, or `all` (default)
        id: Option<String>,
    },
    /// Add a durable note to the file-based memory inbox
    Remember {
        /// Note text
        #[arg(value_name = "TEXT", trailing_var_arg = true, required = true)]
        text: Vec<String>,
        /// Store in global memory instead of workspace memory
        #[arg(long)]
        global: bool,
    },
    /// Consolidate inbox observations into topics
    Dream {
        /// Use global memory
        #[arg(long)]
        global: bool,
    },
    /// List inbox observations
    Observations {
        /// Use global memory
        #[arg(long)]
        global: bool,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Alias for `dream`
    Flush {
        /// Use global memory
        #[arg(long)]
        global: bool,
    },
}

#[derive(Debug, Subcommand)]
enum PluginAction {
    /// List installed plugins and their contributions
    List {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Install a marketplace name, manifest, directory, or git repository
    Install {
        /// Marketplace name, local path, or git URL
        source: String,
        /// Install name (defaults to the file/directory or marketplace name)
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
    },
    /// Reinstall one plugin, or every plugin installed by palicode
    Update {
        /// Plugin name (omit to update all)
        name: Option<String>,
        /// Replace the recorded source with a new path or git URL
        #[arg(long, value_name = "SOURCE")]
        source: Option<String>,
    },
    /// Remove an installed plugin
    Remove {
        /// Plugin name
        name: String,
    },
    /// Search configured marketplace indexes
    Search {
        /// Text to match against plugin names/descriptions
        #[arg(value_name = "QUERY", trailing_var_arg = true)]
        query: Vec<String>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Validate a plugin manifest or directory
    Validate {
        /// Manifest or plugin directory
        path: PathBuf,
    },
    /// Start a plugin and complete the initialize handshake
    Test {
        /// Installed plugin name
        name: String,
    },
    /// Enable a palicode-managed plugin
    Enable {
        /// Plugin name
        name: String,
    },
    /// Disable a palicode-managed plugin
    Disable {
        /// Plugin name
        name: String,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum WorktreeAction {
    /// List kept subagent worktrees
    List,
    /// Apply a worktree diff to the main tree
    Apply {
        /// Worktree path from `palicode worktree list`
        path: PathBuf,
    },
    /// Remove a kept worktree without applying it
    Remove {
        /// Worktree path from `palicode worktree list`
        path: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum PolicyAction {
    /// Print managed-policy status and locks
    Check {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum AuthCommand {
    /// Store an API key (reads stdin when --key is omitted)
    Set {
        /// Provider name from config or a built-in preset
        provider: String,
        /// API key. Prefer stdin or an environment variable on shared machines.
        #[arg(long, value_name = "KEY")]
        key: Option<String>,
    },
    /// Sign in with OAuth (browser by default; API key with --key)
    Login {
        /// Provider name from config or a built-in preset
        provider: String,
        /// Store an API key instead of starting OAuth
        #[arg(long, value_name = "KEY")]
        key: Option<String>,
        /// Use the RFC 8628 device flow (SSH, containers, headless hosts)
        #[arg(long)]
        device: bool,
    },
    /// List providers with stored keys or OAuth tokens (masked)
    List,
    /// Remove a stored key
    Remove {
        /// Provider name
        provider: String,
    },
    /// Alias for `auth remove`
    Logout {
        /// Provider name
        provider: String,
    },
    /// Store an MCP OAuth/access token
    McpSet {
        /// MCP server name from config
        server: String,
        /// Access token. Prefer stdin when omitted.
        #[arg(long, value_name = "TOKEN")]
        token: Option<String>,
        /// Optional refresh token
        #[arg(long, value_name = "TOKEN")]
        refresh: Option<String>,
        /// Optional Unix expiry timestamp
        #[arg(long, value_name = "UNIX")]
        expires_at: Option<i64>,
    },
    /// List MCP servers with stored tokens (masked)
    McpList,
    /// Remove a stored MCP token
    McpRemove {
        /// MCP server name
        server: String,
    },
}

pub async fn run() -> Result<i32> {
    let cli = Cli::parse();
    let cwd = resolve_cwd(cli.cwd.as_deref())?;
    let config_path = match &cli.config {
        Some(path) => path.clone(),
        None => Config::path()?,
    };
    let command = cli.command.unwrap_or(Command::Tui {
        server: None,
        token: None,
        session: None,
    });
    // `config --init` must work before the file exists.
    let config_required = cli.config.is_some() && !matches!(&command, Command::Config { .. });
    let mut config = if config_required && !config_path.is_file() {
        Config::load_from_optional(&config_path, true)?
    } else {
        Config::load_hierarchy_from(&config_path, &cwd)?
    };
    if cli.yes {
        config.general.approval_mode = ApprovalMode::FullAuto;
    } else if let Some(mode) = cli.mode {
        config.general.approval_mode = mode;
    }
    config.enforce_managed_locks()?;
    if let Some(effort) = cli.effort {
        config.general.reasoning_effort = Some(effort);
    }
    if !config.project_trusted
        && (cwd.join(".palicode").exists() || cwd.join(".claude").exists())
        && !matches!(&command, Command::Trust { .. })
    {
        eprintln!(
            "warning: project config/rules in {} are ignored until trusted; run `palicode trust`",
            cwd.display()
        );
    }
    init_logging(&config, cli.verbose);
    // Keep context/pricing fresh like OpenCode: refresh models.dev in the
    // background when the cache is missing or older than a day. `models
    // --refresh` performs its own synchronous refresh.
    if !matches!(&command, Command::Models { refresh: true }) {
        crate::model_catalog::spawn_auto_refresh();
    }
    let ctx = ToolContext::from_config_full(
        &cwd,
        &config.tools,
        &config.web,
        &config.lsp,
        &config.sandbox,
        &config.mcp,
        config.project_trusted,
    )?;

    let exit_code = match command {
        Command::Tui {
            server,
            token,
            session,
        } => {
            if let Some(server) = server {
                run_remote_dashboard(&server, token.as_deref(), session, config.tui.mouse).await?;
            } else {
                crate::ui::run(
                    config,
                    config_path,
                    ctx,
                    cli.provider,
                    cli.model,
                    None,
                    cli.agent,
                )
                .await?;
            }
            0
        }
        Command::Dashboard {
            resume,
            server,
            token,
            session,
        } => {
            if let Some(server) = server {
                run_remote_dashboard(
                    &server,
                    token.as_deref(),
                    session.or(resume),
                    config.tui.mouse,
                )
                .await?;
            } else {
                let manager = crate::background::SessionManager::from_config(
                    config.clone(),
                    ctx.clone(),
                    cli.provider.as_deref(),
                    cli.model.as_deref(),
                )
                .await?;
                let initial = manager
                    .create_session(crate::background::NewSessionOptions {
                        resume_id: resume,
                        ..crate::background::NewSessionOptions::default()
                    })
                    .await?;
                crate::dashboard::run(
                    std::sync::Arc::new(manager),
                    Some(initial.id),
                    config.tui.mouse,
                )
                .await?;
            }
            0
        }
        Command::Resume { id } => {
            crate::ui::run(
                config,
                config_path,
                ctx,
                cli.provider,
                cli.model,
                id,
                cli.agent,
            )
            .await?;
            0
        }
        Command::Sessions { action } => {
            match action {
                None | Some(SessionsAction::List) => list_sessions(&cwd),
                Some(SessionsAction::Fork { id, title }) => {
                    fork_session(&id, title.as_deref())?;
                }
                Some(SessionsAction::Share { id, format, output }) => {
                    share_session(&cwd, &id, format, output.as_deref())?;
                }
            }
            0
        }
        Command::Import {
            source,
            path,
            title,
            session,
            json,
        } => {
            let options = crate::import::ImportOptions {
                title,
                session,
                cwd: cwd.clone(),
            };
            let reports = crate::import::import(source, &path, &options)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&reports)?);
            } else {
                for report in &reports {
                    println!(
                        "imported {} session {} · {} messages · {} turns · {}",
                        report.source,
                        report.session.id,
                        report.messages,
                        report.session.turns,
                        report.session.title
                    );
                    println!("resume with: palicode resume {}", report.session.id);
                }
            }
            0
        }
        Command::Search {
            query,
            json,
            limit,
            kind,
        } => {
            let query = query.join(" ");
            if query.trim().is_empty() {
                bail!("search requires a query");
            }
            search::run(&cwd, query.trim(), kind, limit, json)?;
            0
        }
        Command::Serve { host, port, token } => {
            let options = crate::server::ServerOptions {
                host,
                port,
                token,
                provider: cli.provider,
                model: cli.model,
            };
            crate::server::run(config, ctx, options).await?;
            0
        }
        Command::Pair { host, port, token } => {
            let options = crate::server::ServerOptions {
                host,
                port,
                token,
                provider: cli.provider,
                model: cli.model,
            };
            crate::server::run_pair(config, ctx, options).await?;
            0
        }
        Command::Index { args } => index::run(&args)?,
        Command::Codemod { args } => {
            let mut command = vec!["codemod".to_string()];
            command.extend(args);
            index::run(&command)?
        }
        Command::Acp => {
            crate::acp::run(config, ctx, cli.provider, cli.model).await?;
            0
        }
        Command::Repl => {
            session::repl(config, ctx, cli.provider, cli.model, cli.agent).await?;
            0
        }
        Command::Run {
            output_format,
            input_format,
            include_partial_messages,
            allowed_tools,
            disallowed_tools,
            tools,
            system_prompt,
            append_system_prompt,
            max_turns,
            max_budget_usd,
            json_schema,
            prompt,
        } => {
            let prompt = if matches!(input_format, InputFormat::StreamJson) {
                String::new()
            } else {
                collect_prompt(prompt).await?
            };
            let options = session::RunOptions {
                output_format,
                input_format,
                include_partial_messages,
                allowed_tools,
                disallowed_tools,
                tools,
                system_prompt,
                append_system_prompt,
                max_turns,
                max_budget_usd,
                json_schema,
                agent: cli.agent.clone(),
            };
            session::run_once(config, ctx, cli.provider, cli.model, prompt, options).await?
        }
        Command::Workflow { file, json, check } => {
            if check {
                let workflow = crate::workflows::load(&file)?;
                println!(
                    "workflow '{}' is valid ({} steps, agent budget {}, parallel {})",
                    workflow.name,
                    workflow.steps.len(),
                    workflow.agent_budget,
                    workflow.max_parallel
                );
                return Ok(0);
            }
            let resolved =
                provider::resolve(&config, cli.provider.as_deref(), cli.model.as_deref()).await?;
            let report = crate::workflows::run_path(
                &file,
                resolved.provider,
                resolved.model,
                config.general.reasoning_effort.clone(),
                config.clone(),
                ctx.clone(),
            )
            .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", report.render());
            }
            if report.is_success() { 0 } else { 1 }
        }
        Command::Models { refresh } => {
            list_models(&config, refresh).await;
            0
        }
        Command::Permissions { json } => {
            print_permissions(&config, &cwd, json);
            0
        }
        Command::Policy { action } => match action {
            PolicyAction::Check { json } => {
                policy::check(&config, json)?;
                0
            }
        },
        Command::Trust { revoke } => {
            handle_trust(&cwd, revoke)?;
            0
        }
        Command::Auth { action } => {
            auth_command(action, &config).await?;
            0
        }
        Command::Plugin { action } => {
            plugin_command(&cwd, &config, action).await?;
            0
        }
        Command::Memory { action } => {
            memory_command(&cwd, action)?;
            0
        }
        Command::Completions { shell } => {
            print_completions(&shell)?;
            0
        }
        Command::Man => {
            print_man();
            0
        }
        Command::Doctor { offline } => doctor::run(&config, &config_path, &cwd, offline).await,
        Command::Bench {
            suite,
            json,
            list,
            check,
            filter,
        } => {
            bench::run(
                &config,
                cli.provider.as_deref(),
                cli.model.as_deref(),
                &suite,
                json,
                list,
                check,
                filter.as_deref(),
            )
            .await?
        }
        Command::Perf {
            lines,
            frames,
            json,
        } => {
            perf::run(&config, config_path, ctx, lines, frames, json)?;
            0
        }
        Command::Purge { yes, all } => {
            maintenance::purge(yes, all)?;
            0
        }
        Command::Cleanup { days } => {
            maintenance::cleanup(days.unwrap_or(config.retention.days))?;
            0
        }
        Command::Update { check } => {
            let client = crate::update::UpdateClient::new()?;
            let status = client.check().await?;
            if status.update_available {
                println!(
                    "palicode {} is available (current {}): {}",
                    status.latest, status.current, status.release.html_url
                );
                if !check {
                    let target = crate::update::current_exe()?;
                    let path = client.install(&status.release, &target).await?;
                    println!("updated {}", path.display());
                }
            } else {
                println!("palicode {} is up to date", status.current);
            }
            0
        }
        Command::Tools => {
            list_tools(&cwd, &config);
            0
        }
        Command::Record {
            session,
            name,
            output,
            force,
            json,
        } => record::run(
            &cwd,
            record::RecordOptions {
                session,
                name,
                output,
                force,
                json,
            },
        )?,
        Command::Release {
            bump,
            version,
            dry_run,
            yes,
            push,
            changelog,
            json,
        } => release::run(
            &cwd,
            release::ReleaseOptions {
                bump,
                version,
                dry_run,
                yes,
                push,
                changelog,
                json,
            },
        )?,
        Command::Mcp { action } => match action {
            McpAction::Serve { full } => {
                crate::mcp_server::serve(&config, &ctx, full).await?;
                0
            }
        },
        Command::Review {
            pr,
            diff,
            comment,
            yes,
            json,
        } => {
            forge::review(
                config,
                &ctx,
                cli.provider.as_deref(),
                cli.model.as_deref(),
                forge::ReviewOptions {
                    pr,
                    diff,
                    comment,
                    yes,
                    json,
                },
            )
            .await?
        }
        Command::Issue {
            reference,
            yes,
            dry_run,
            no_pr,
            branch,
            json,
        } => {
            forge::issue(
                config,
                &ctx,
                cli.provider.as_deref(),
                cli.model.as_deref(),
                forge::IssueOptions {
                    reference,
                    yes,
                    dry_run,
                    no_pr,
                    branch,
                    json,
                },
            )
            .await?
        }
        Command::Ci { action } => match action {
            CiAction::Fix {
                run,
                log,
                yes,
                json,
            } => {
                forge::ci_fix(
                    config,
                    &ctx,
                    cli.provider.as_deref(),
                    cli.model.as_deref(),
                    forge::CiOptions {
                        run,
                        log,
                        yes,
                        json,
                    },
                )
                .await?
            }
        },
        Command::Init {
            template,
            dir,
            force,
        } => init::run(&cwd, template, dir, force)?,
        Command::Adr { action } => adr::run(action, &cwd)?,
        Command::Architecture { json } => architecture::run_architecture(&cwd, json)?,
        Command::Explain { path, diff, json } => {
            architecture::run_explain(&cwd, path.as_deref(), diff, json)?
        }
        Command::Health { json, quick, save } => health::run(&cwd, json, quick, save).await?,
        Command::Conventions { refresh, json } => {
            if refresh {
                let path = crate::context::conventions::refresh(&cwd)?;
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"path": path.display().to_string()})
                    );
                } else {
                    println!("wrote {}", path.display());
                }
            } else if let Some(text) = crate::context::conventions::load(&cwd) {
                if json {
                    println!("{}", serde_json::json!({"text": text}));
                } else {
                    print!("{text}");
                }
            } else {
                let text = crate::context::conventions::detect(&cwd);
                if json {
                    println!("{}", serde_json::json!({"text": text, "saved": false}));
                } else {
                    println!("# Not saved yet; run `palicode conventions --refresh`");
                    print!("{text}");
                }
            }
            0
        }
        Command::Semantic { action } => semantic::run(action, &config, &cwd).await?,
        Command::Skill { action } => skill::run(action, &config, &cwd).await?,
        Command::Agents { json } => {
            agents::run(&config, &cwd, json)?;
            0
        }
        Command::Worktree { action } => {
            worktree::run(action)?;
            0
        }
        Command::Stats {
            days,
            all,
            project,
            json,
            full,
            models,
            tools,
            cost,
        } => {
            stats::run(
                stats::StatsOptions {
                    days,
                    all,
                    project,
                    json,
                    full,
                    models,
                    tools,
                    cost,
                },
                &cwd,
            )?;
            0
        }
        Command::Config { init, force, show } => {
            handle_config(&config, &config_path, init, force, show)?;
            0
        }
        Command::Theme { action } => {
            handle_theme(&config, &config_path, action)?;
            0
        }
    };
    Ok(exit_code)
}

fn print_completions(shell: &str) -> Result<()> {
    let commands = "tui dashboard resume sessions import search serve pair acp repl run workflow models permissions policy trust auth plugin memory tools stats worktree completions man doctor purge cleanup update config theme help";
    match shell.to_ascii_lowercase().as_str() {
        "bash" => println!(
            r#"_palicode() {{
  local cur prev
  COMPREPLY=()
  cur="${{COMP_WORDS[COMP_CWORD]}}"
  prev="${{COMP_WORDS[COMP_CWORD-1]}}"
  if [ "$COMP_CWORD" -eq 1 ]; then
    COMPREPLY=( $(compgen -W "{commands}" -- "$cur") )
  fi
}}
complete -F _palicode palicode"#
        ),
        "zsh" => println!(
            r#"#compdef palicode
_palicode() {{
  local -a commands
  commands=({commands})
  _describe 'command' commands
}}
compdef _palicode palicode"#
        ),
        "fish" => {
            for command in commands.split_whitespace() {
                println!("complete -c palicode -n '__fish_use_subcommand' -a {command}");
            }
        }
        "powershell" | "pwsh" => println!(
            "Register-ArgumentCompleter -Native -CommandName palicode -ScriptBlock {{ param($wordToComplete, $commandAst, $cursorPosition) @('{}') | Where-Object {{ $_ -like \"$wordToComplete*\" }} | ForEach-Object {{ [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }} }}",
            commands.replace(' ', "','")
        ),
        other => bail!("unsupported shell '{other}' (bash, zsh, fish, powershell)"),
    }
    Ok(())
}

fn print_man() {
    println!(
        r#".TH PALICODE 1
.SH NAME
palicode \- shortcut-driven terminal coding agent
.SH SYNOPSIS
.B palicode
[\fIOPTIONS\fR] [\fICOMMAND\fR]
.SH DESCRIPTION
palicode is a provider-agnostic coding agent with a TUI, REPL, and scriptable headless mode.
.SH COMMANDS
.TP
.B tui
Launch the terminal UI, or attach to a remote serve URL with --server.
.TP
.B dashboard
Open the multi-session dashboard with background sessions and queued prompts.
.TP
.B repl
Interactive REPL with slash commands.
.TP
.B run
Run a prompt headlessly. Supports --output-format text|json|stream-json.
.TP
.B import
Import a Claude, OpenCode, or Codex session (--from).
.TP
.B pair
Start the local server and open the browser dashboard.
.TP
.B workflow
Run a dependency-aware subagent workflow from a TOML file.
.TP
.B doctor
Diagnose config, state, providers, sandbox, and hooks.
.TP
.B trust
Trust the current workspace's .palicode configuration.
.TP
.B purge
Delete local state, caches, transcripts, and spill files.
.TP
.B update
Check for or install a newer signed-checksum release from GitHub Releases.
.SH OPTIONS
.TP
.B --cwd DIR
Working directory / sandbox root.
.TP
.B --config PATH
Configuration file.
.TP
.B --provider NAME
Provider name.
.TP
.B --model MODEL
Model override.
.TP
.B --mode MODE
suggest, auto-edit, full-auto, plan, dont-ask, or bypass-permissions.
.SH FILES
~/.config/palicode/config.toml, ~/.local/share/palicode/.
.SH SEE ALSO
https://github.com/palicode/palicode"#
    );
}

async fn run_remote_dashboard(
    server: &str,
    token: Option<&str>,
    session: Option<String>,
    mouse: bool,
) -> Result<()> {
    let token = token
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var("PALICODE_SERVER_TOKEN")
                .ok()
                .filter(|token| !token.trim().is_empty())
        })
        .context("remote attach requires --token or PALICODE_SERVER_TOKEN")?;
    let client = crate::remote::RemoteClient::new(server, token)?;
    client
        .health()
        .await
        .with_context(|| format!("cannot reach remote palicode server at {server}"))?;
    crate::dashboard::run(std::sync::Arc::new(client), session, mouse).await
}

fn parse_effort_arg(value: &str) -> std::result::Result<String, String> {
    crate::config::parse_effort(value).map_err(|err| err.to_string())
}

fn parse_approval_mode(value: &str) -> std::result::Result<ApprovalMode, String> {
    ApprovalMode::parse(value).ok_or_else(|| {
        format!(
            "invalid approval mode '{value}' (expected suggest, auto-edit, full-auto, plan, dont-ask, or bypass-permissions)"
        )
    })
}

fn resolve_cwd(given: Option<&Path>) -> Result<PathBuf> {
    let explicit = given.is_some();
    let path = match given {
        Some(path) => path.to_path_buf(),
        None => std::env::current_dir().context("cannot determine current directory")?,
    };
    let path = path
        .canonicalize()
        .with_context(|| format!("cannot resolve working directory {}", path.display()))?;
    if !path.is_dir() {
        bail!("{} is not a directory", path.display());
    }
    // When launched implicitly, scope sessions to the repository root so the
    // same project shares one workspace even from a subdirectory.
    if !explicit && let Some(root) = find_git_root(&path) {
        return Ok(root);
    }
    Ok(path)
}

fn find_git_root(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|candidate| candidate.join(".git").exists())
        .map(Path::to_path_buf)
}

fn init_logging(config: &Config, verbose: u8) {
    let level = match verbose {
        0 => config.general.log_level.clone(),
        1 => "debug".to_string(),
        _ => "trace".to_string(),
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::try_new(format!("palicode={level},warn"))
            .unwrap_or_else(|_| EnvFilter::new("warn"))
    });
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true)
        .with_ansi(std::io::stderr().is_terminal())
        .compact();
    if let Some(path) = &config.retention.log_file {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let writer = move || file.try_clone().expect("log file clone");
            let _ = builder.with_writer(writer).try_init();
        }
    } else {
        let _ = builder.with_writer(std::io::stderr).try_init();
    }

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|location| format!("{}:{}", location.file(), location.line()))
            .unwrap_or_else(|| "unknown".to_string());
        let message = format!("panic at {location}: {info}");
        eprintln!("{message}");
        if let Some(base) = dirs::data_local_dir() {
            let dir = base.join(crate::config::APP_NAME);
            let _ = std::fs::create_dir_all(&dir);
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            let _ = std::fs::write(dir.join(format!("crash-{stamp}.log")), &message);
        }
        previous(info);
    }));
}

async fn collect_prompt(parts: Vec<String>) -> Result<String> {
    let joined = parts.join(" ");
    if !joined.trim().is_empty() {
        return Ok(joined);
    }
    if std::io::stdin().is_terminal() {
        bail!("no prompt provided; pass one as an argument or pipe it via stdin");
    }

    let mut input = String::new();
    tokio::io::stdin()
        .read_to_string(&mut input)
        .await
        .context("cannot read prompt from stdin")?;
    if input.trim().is_empty() {
        bail!("no prompt provided on stdin");
    }
    Ok(input)
}

async fn list_models(config: &Config, refresh: bool) {
    if refresh {
        match provider::build_client() {
            Ok(client) => match crate::model_catalog::refresh_models_dev(&client).await {
                Ok(report) => println!(
                    "refreshed {} models from {} -> {}",
                    report.models,
                    report.source,
                    report.cache_path.display()
                ),
                Err(err) => eprintln!(
                    "warning: models.dev refresh failed: {err:#}\nusing the cached/embedded catalog"
                ),
            },
            Err(err) => eprintln!("warning: cannot build HTTP client: {err:#}"),
        }
    }
    let catalog = crate::model_catalog::catalog();
    let cache = crate::model_catalog::cache_path()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "unavailable".to_string());
    println!("model catalog: {} entries; cache: {cache}", catalog.len());
    println!();
    let probes = provider::probe_all(config).await;
    for probe in probes {
        let disabled = if probe.enabled { "" } else { " [disabled]" };
        match probe.model_count() {
            Some(count) => println!(
                "{} ({count} models){disabled}{}",
                probe.name,
                if probe.has_credentials {
                    ""
                } else {
                    " [no API key; browsing only]"
                }
            ),
            None => println!("{}{disabled}", probe.name),
        }
        println!("  {}", probe.base_url);
        match probe.result {
            Ok(models) if models.is_empty() => println!("  (no models advertised)"),
            Ok(models) => {
                for model in models {
                    match crate::model_catalog::context_window_for(Some(&probe.name), &model) {
                        Some(context) => println!(
                            "  - {model}  ({} ctx)",
                            crate::token::format_tokens(context)
                        ),
                        None => println!("  - {model}"),
                    }
                }
            }
            Err(reason) => println!("  ! {reason}"),
        }
        println!();
    }
    let unconfigured: Vec<_> = provider::presets::PRESETS
        .iter()
        .filter(|preset| config.provider(preset.name).is_none())
        .collect();
    if !unconfigured.is_empty() {
        println!("Built-in presets (use --provider <name>):");
        for preset in unconfigured {
            let cfg = preset.to_config();
            let status = if preset.local {
                "ready"
            } else if cfg.has_credentials() {
                "credential found"
            } else {
                "no credential"
            };
            println!(
                "  {:<12} {:<28} {} ({})",
                preset.name,
                preset.base_url,
                status,
                preset.credential_hint()
            );
        }
    }
}

fn list_sessions(cwd: &Path) {
    let store = match crate::state::StateStore::open() {
        Ok(store) => store,
        Err(err) => {
            eprintln!("error: cannot open state database: {err:#}");
            return;
        }
    };
    let cwd = cwd.display().to_string();
    println!("Project: {cwd}");
    match store.list_sessions_for_cwd(&cwd) {
        Ok(sessions) if sessions.is_empty() => {
            println!("No durable sessions for this project yet.")
        }
        Ok(sessions) => {
            let now = crate::state::now_epoch();
            for session in sessions {
                let age = now.saturating_sub(session.updated_at).max(0);
                println!(
                    "{}  {:<11}  {:>6}s ago  {:>3} turns  {}",
                    session.id, session.status, age, session.turns, session.title
                );
            }
        }
        Err(err) => eprintln!("error: cannot list sessions: {err:#}"),
    }
}

fn fork_session(id: &str, title: Option<&str>) -> Result<()> {
    let store = crate::state::StateStore::open().context("cannot open state database")?;
    let fork = store.fork_session(id, title)?;
    println!("forked {id} -> {}", fork.id);
    println!("title: {}", fork.title);
    println!("resume with: palicode resume {}", fork.id);
    Ok(())
}

fn share_session(cwd: &Path, id: &str, format: ShareFormat, output: Option<&Path>) -> Result<()> {
    let store = crate::state::StateStore::open().context("cannot open state database")?;
    let session = store
        .get_session(id)?
        .with_context(|| format!("unknown session '{id}'"))?;
    let messages = store.load_messages(id)?;
    let text = match format {
        ShareFormat::Markdown => crate::share::markdown(&session, &messages),
        ShareFormat::Json => crate::share::json(&session, &messages)?,
    };
    match output {
        Some(path) => {
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                cwd.join(path)
            };
            std::fs::write(&path, text)
                .with_context(|| format!("cannot write {}", path.display()))?;
            println!("wrote {}", path.display());
        }
        None => print!("{text}"),
    }
    Ok(())
}

fn list_tools(cwd: &Path, config: &Config) {
    let registry = ToolRegistry::for_config_at(config, cwd);
    for name in registry.names() {
        if let Some(tool) = registry.get(name) {
            let kind = if tool.read_only() {
                "read-only"
            } else {
                "mutating"
            };
            println!("{name}  [{kind}]");
            println!("  {}", tool.description());
        }
    }
}

fn print_permissions(config: &Config, cwd: &Path, json: bool) {
    let engine = crate::approval::PermissionEngine::new(
        config.general.approval_mode,
        &config.permissions,
        cwd,
    );
    let lines = engine.rules_summary();
    if json {
        let rules: Vec<serde_json::Value> = config
            .permissions
            .rules
            .iter()
            .map(|rule| {
                serde_json::json!({
                    "tool": rule.tool,
                    "pattern": rule.pattern,
                    "action": match rule.action {
                        crate::config::PermissionAction::Allow => "allow",
                        crate::config::PermissionAction::Ask => "ask",
                        crate::config::PermissionAction::Deny => "deny",
                    },
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "mode": config.general.approval_mode.to_string(),
                "trusted": config.project_trusted,
                "rules": rules,
                "policy": config.permissions.policy.iter().map(|rule| {
                    serde_json::json!({
                        "action": rule.action,
                        "resource": rule.resource,
                        "effect": match rule.effect {
                            crate::config::PermissionAction::Allow => "allow",
                            crate::config::PermissionAction::Ask => "ask",
                            crate::config::PermissionAction::Deny => "deny",
                        },
                    })
                }).collect::<Vec<_>>(),
                "additional_directories": config.permissions.additional_directories,
                "claude_compat": {
                    "allow": config.permissions.allow,
                    "ask": config.permissions.ask,
                    "deny": config.permissions.deny,
                }
            }))
            .unwrap_or_default()
        );
        return;
    }
    println!("workspace: {}", cwd.display());
    println!(
        "trust: {}",
        if config.project_trusted {
            "trusted"
        } else {
            "NOT trusted (project rules ignored; run `palicode trust`)"
        }
    );
    for line in lines {
        println!("{line}");
    }
}

async fn plugin_command(cwd: &Path, config: &Config, action: PluginAction) -> Result<()> {
    match action {
        PluginAction::List { json } => {
            let plugins = crate::plugins::list(cwd);
            if json {
                let values: Vec<serde_json::Value> = plugins
                    .iter()
                    .map(|plugin| {
                        serde_json::json!({
                            "name": plugin.manifest.plugin.name,
                            "version": plugin.manifest.plugin.version,
                            "api_version": plugin.manifest.api_version,
                            "permissions": plugin.manifest.plugin.permissions,
                            "description": plugin.manifest.plugin.description,
                            "command": plugin.manifest.plugin.command,
                            "args": plugin.manifest.plugin.args,
                            "path": plugin.path.display().to_string(),
                            "trusted": config.project_trusted,
                            "tools": plugin.manifest.plugin.tools.iter().map(|tool| {
                                serde_json::json!({
                                    "name": tool.name,
                                    "description": tool.description,
                                    "read_only": tool.read_only,
                                    "timeout_secs": tool.timeout_secs,
                                })
                            }).collect::<Vec<_>>(),
                            "commands": plugin.manifest.plugin.commands,
                            "skills": plugin.manifest.plugin.skills,
                            "agents": plugin.manifest.plugin.agents,
                            "hooks": plugin.manifest.plugin.hooks.len() + plugin.manifest.plugin.hook_files.len(),
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&values)?);
                return Ok(());
            }
            if plugins.is_empty() {
                println!("No plugins in {}", cwd.join(".palicode/plugins").display());
            } else {
                for plugin in plugins {
                    println!(
                        "{}  ·  {}  ·  {}",
                        plugin.manifest.plugin.name,
                        plugin.manifest.plugin.description,
                        plugin.path.display()
                    );
                    for tool in &plugin.manifest.plugin.tools {
                        println!(
                            "  plugin__{}__{}  [{}]  {}",
                            plugin.manifest.plugin.name,
                            tool.name,
                            if tool.read_only {
                                "read-only"
                            } else {
                                "mutating"
                            },
                            tool.description
                        );
                    }
                    let commands = plugin.manifest.plugin.commands.len();
                    let skills = plugin.manifest.plugin.skills.len();
                    let agents = plugin.manifest.plugin.agents.len();
                    let hooks = plugin.manifest.plugin.hooks.len()
                        + plugin.manifest.plugin.hook_files.len();
                    if commands + skills + agents + hooks > 0 {
                        println!(
                            "  contributes: {commands} command path(s), {skills} skill path(s), \
                             {agents} agent path(s), {hooks} hook source(s)"
                        );
                    }
                }
            }
            let installed = crate::plugins::installed(cwd);
            if installed.is_empty() {
                println!("no palicode-managed installs (use `palicode plugin search`)");
            } else {
                println!("installed:");
                for record in installed {
                    println!(
                        "  {:<18} v{:<8} {:<8} {}",
                        record.name,
                        if record.version.is_empty() {
                            "-"
                        } else {
                            &record.version
                        },
                        if record.enabled {
                            "enabled"
                        } else {
                            "disabled"
                        },
                        record.source
                    );
                }
            }
            if !config.project_trusted {
                println!("note: project plugins are inert until `palicode trust`");
            }
        }
        PluginAction::Install { source, name } => {
            let path = if plugin_source_like(&source) {
                crate::plugins::install(cwd, &source, name.as_deref())?
            } else {
                crate::plugins::install_from_marketplace(cwd, &source, name.as_deref())?
            };
            println!("installed plugin at {}", path.display());
            if !config.project_trusted {
                println!("run `palicode trust` before the plugin will load");
            }
        }
        PluginAction::Update { name, source } => {
            let updated = crate::plugins::update(cwd, name.as_deref(), source.as_deref())?;
            for path in updated {
                println!("updated {}", path.display());
            }
        }
        PluginAction::Remove { name } => {
            let path = crate::plugins::remove(cwd, &name)?;
            println!("removed {}", path.display());
        }
        PluginAction::Search { query, json } => {
            let query = query.join(" ");
            let entries = crate::plugins::marketplace_search(cwd, &query);
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else if entries.is_empty() {
                println!("No marketplace entries matched '{query}'");
            } else {
                for entry in entries {
                    let version = entry
                        .version
                        .as_deref()
                        .map(|version| format!(" v{version}"))
                        .unwrap_or_default();
                    println!(
                        "{}{}  ·  {}  ·  {}",
                        entry.name, version, entry.description, entry.source
                    );
                }
            }
        }
        PluginAction::Validate { path } => {
            let warnings = crate::plugins::validate_path(&path)?;
            println!("valid plugin: {}", path.display());
            for warning in warnings {
                println!("warning: {warning}");
            }
        }
        PluginAction::Test { name } => {
            crate::plugins::test_plugin(cwd, &name).await?;
            println!("plugin '{name}' initialized successfully");
        }
        PluginAction::Enable { name } => {
            crate::plugins::set_enabled(cwd, &name, true)?;
            println!("enabled plugin '{name}'");
        }
        PluginAction::Disable { name } => {
            crate::plugins::set_enabled(cwd, &name, false)?;
            println!("disabled plugin '{name}'");
        }
    }
    Ok(())
}

fn plugin_source_like(source: &str) -> bool {
    Path::new(source).exists()
        || source.starts_with("http://")
        || source.starts_with("https://")
        || source.starts_with("git@")
        || source.starts_with("ssh://")
        || source.ends_with(".git")
}

fn memory_command(cwd: &Path, action: MemoryAction) -> Result<()> {
    let store = crate::state::StateStore::open().context("cannot open state database")?;
    let project = cwd.display().to_string();
    match action {
        MemoryAction::List { json, all } => {
            let status = if all { None } else { Some("pending") };
            let candidates = store.list_memory_candidates(&project, status)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&candidates)?);
                return Ok(());
            }
            if candidates.is_empty() {
                println!("No memory candidates for this project.");
                return Ok(());
            }
            for candidate in candidates {
                println!(
                    "[{}] {:<9} {:<9} {}",
                    candidate.id, candidate.kind, candidate.status, candidate.content
                );
            }
        }
        MemoryAction::Merge { id } => {
            let ids = memory_ids(id.as_deref())?;
            let merged = crate::autolearn::merge_pending(&store, cwd, ids.as_deref())?;
            if merged.is_empty() {
                println!("No pending memories to merge.");
            } else {
                println!(
                    "merged {} fact(s) into {}",
                    merged.len(),
                    cwd.join("PALICODE.md").display()
                );
                for fact in merged {
                    println!("  - {fact}");
                }
            }
        }
        MemoryAction::Dismiss { id } => {
            let ids = memory_ids(id.as_deref())?;
            let dismissed = crate::autolearn::dismiss_pending(&store, cwd, ids.as_deref())?;
            println!("dismissed {dismissed} memory candidate(s)");
        }
        MemoryAction::Remember { text, global } => {
            let note = text.join(" ");
            let scope = if global {
                crate::memory::v2::Scope::Global
            } else {
                crate::memory::v2::Scope::Workspace
            };
            let path = crate::memory::v2::remember(cwd, scope, &note)?;
            println!("remembered in {}", path.display());
        }
        MemoryAction::Dream { global } | MemoryAction::Flush { global } => {
            let scope = if global {
                crate::memory::v2::Scope::Global
            } else {
                crate::memory::v2::Scope::Workspace
            };
            let report = crate::memory::v2::dream(cwd, scope)?;
            println!(
                "consolidated {} observation(s) into {} topic(s); archived {}",
                report.processed, report.topics, report.archived
            );
        }
        MemoryAction::Observations { global, json } => {
            let scope = if global {
                crate::memory::v2::Scope::Global
            } else {
                crate::memory::v2::Scope::Workspace
            };
            let observations = crate::memory::v2::observations(cwd, scope)?;
            if json {
                let rows: Vec<serde_json::Value> = observations
                    .iter()
                    .map(|observation| {
                        serde_json::json!({
                            "path": observation.path.display().to_string(),
                            "content": observation.content,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if observations.is_empty() {
                println!("No pending observations. Use `palicode memory remember <text>`.");
            } else {
                for observation in observations {
                    println!(
                        "{}\n{}\n",
                        observation.path.display(),
                        observation.content.trim()
                    );
                }
            }
        }
    }
    Ok(())
}

fn memory_ids(id: Option<&str>) -> Result<Option<Vec<i64>>> {
    match id {
        None | Some("all") => Ok(None),
        Some(id) => Ok(Some(vec![
            id.parse::<i64>()
                .with_context(|| format!("invalid memory id '{id}'"))?,
        ])),
    }
}

fn store_api_key(provider: &str, key: Option<String>, config: &Config) -> Result<()> {
    let known = config.provider(provider).is_some() || provider::presets::get(provider).is_some();
    if !known {
        eprintln!(
            "warning: '{provider}' is not a built-in preset or configured provider; \
             stored keys work if you add a [[providers.list]] block with that name"
        );
    }
    let key = match key {
        Some(key) => key,
        None => {
            eprintln!("Paste the API key for '{provider}', then press Ctrl-D:");
            let mut buffer = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut buffer)
                .context("cannot read API key from stdin")?;
            buffer.trim().to_string()
        }
    };
    let path = crate::credentials::set_key(provider, &key)?;
    println!("stored key for '{provider}' in {}", path.display());
    println!("keys are written with user-only permissions (0600 on Unix)");
    if let Some(preset) = provider::presets::get(provider) {
        println!(
            "use it with: palicode --provider {} (default model: {})",
            preset.name,
            if preset.default_model.is_empty() {
                "auto"
            } else {
                &preset.default_model
            }
        );
    }
    Ok(())
}

async fn auth_command(action: AuthCommand, config: &Config) -> Result<()> {
    match action {
        AuthCommand::Set { provider, key } => {
            store_api_key(&provider, key, config)?;
        }
        AuthCommand::Login {
            provider,
            key,
            device,
        } => {
            if let Some(key) = key {
                store_api_key(&provider, Some(key), config)?;
                return Ok(());
            }
            let Some(endpoints) = provider::presets::oauth_for(&provider) else {
                eprintln!(
                    "'{provider}' has no built-in OAuth client yet; falling back to an API key."
                );
                store_api_key(&provider, None, config)?;
                return Ok(());
            };
            let client = provider::build_client()?;
            let tokens = if device {
                if endpoints.device_authorization_url.is_none() {
                    anyhow::bail!(
                        "'{provider}' does not support device authorization; omit --device for the browser flow"
                    );
                }
                crate::oauth::device_login(&endpoints, &client).await?
            } else {
                crate::oauth::browser_login(&endpoints, &client).await?
            };
            let path =
                crate::credentials::set_oauth(&provider, tokens.into_credential(&endpoints))?;
            println!("signed in to '{provider}'");
            println!("OAuth tokens stored in {}", path.display());
            println!("tokens are written with user-only permissions (0600 on Unix)");
            if let Some(preset) = provider::presets::get(&provider) {
                println!(
                    "use it with: palicode --provider {} (default model: {})",
                    preset.name,
                    if preset.default_model.is_empty() {
                        "auto"
                    } else {
                        &preset.default_model
                    }
                );
            }
        }
        AuthCommand::List => {
            let credentials = crate::credentials::load()?;
            if credentials.providers.is_empty() {
                println!(
                    "no stored credentials; use `palicode auth login <provider>` or `palicode auth set <provider>`"
                );
            } else {
                for (provider, credential) in &credentials.providers {
                    if let Some(oauth) = &credential.oauth {
                        let expiry = oauth
                            .expires_at
                            .map(|value| format!("  expires {value}"))
                            .unwrap_or_default();
                        let refresh = if oauth.refresh_token.is_some() {
                            "  + refresh"
                        } else {
                            ""
                        };
                        println!(
                            "{provider}: oauth {}{refresh}{expiry}",
                            mask_key(&oauth.access_token)
                        );
                    } else {
                        println!("{provider}: {}", mask_key(&credential.api_key));
                    }
                }
            }
            println!("credentials: {}", crate::credentials::path()?.display());
        }
        AuthCommand::Remove { provider } | AuthCommand::Logout { provider } => {
            let path = crate::credentials::remove_key(&provider)?;
            println!("removed key for '{provider}' from {}", path.display());
        }
        AuthCommand::McpSet {
            server,
            token,
            refresh,
            expires_at,
        } => {
            let token = match token {
                Some(token) => token,
                None => {
                    eprintln!("Paste the MCP access token for '{server}', then press Ctrl-D:");
                    let mut buffer = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut buffer)
                        .context("cannot read MCP token from stdin")?;
                    buffer.trim().to_string()
                }
            };
            let path =
                crate::credentials::set_mcp_token(&server, &token, refresh.as_deref(), expires_at)?;
            println!("stored MCP token for '{server}' in {}", path.display());
        }
        AuthCommand::McpList => {
            let credentials = crate::credentials::load()?;
            if credentials.mcp.is_empty() {
                println!("no stored MCP tokens; use `palicode auth mcp-set <server>`");
            } else {
                for (server, credential) in &credentials.mcp {
                    let expiry = credential
                        .expires_at
                        .map(|value| format!("  expires {value}"))
                        .unwrap_or_default();
                    let refresh = if credential.refresh_token.is_some() {
                        "  + refresh"
                    } else {
                        ""
                    };
                    println!(
                        "{server}: {}{refresh}{expiry}",
                        mask_key(&credential.access_token)
                    );
                }
            }
            println!("credentials: {}", crate::credentials::path()?.display());
        }
        AuthCommand::McpRemove { server } => {
            let path = crate::credentials::remove_mcp_token(&server)?;
            println!("removed MCP token for '{server}' from {}", path.display());
        }
    }
    Ok(())
}

fn mask_key(key: &str) -> String {
    let key = key.trim();
    if key.len() <= 8 {
        return "••••".to_string();
    }
    let prefix: String = key.chars().take(4).collect();
    let suffix: String = key
        .chars()
        .rev()
        .take(4)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{prefix}…{suffix}")
}

fn handle_trust(cwd: &Path, revoke: bool) -> Result<()> {
    if revoke {
        let removed = crate::trust::revoke(cwd)?;
        if removed {
            println!("revoked trust for {}", cwd.display());
        } else {
            println!("{} was not trusted", cwd.display());
        }
    } else {
        let path = crate::trust::trust(cwd)?;
        println!("trusted {} (record: {})", cwd.display(), path.display());
        println!("project config, rules, and imports will load on the next run");
    }
    Ok(())
}

fn handle_theme(config: &Config, path: &Path, action: ThemeAction) -> Result<()> {
    match action {
        ThemeAction::List => {
            println!("current: {}", config.general.theme);
            println!("themes:");
            for name in
                std::iter::once("auto").chain(crate::ui::theme::Theme::available().iter().copied())
            {
                let marker = if name == config.general.theme {
                    "*"
                } else {
                    " "
                };
                println!("  {marker} {name}");
            }
        }
        ThemeAction::Set { name } => {
            let key = name.trim().to_ascii_lowercase();
            let valid =
                key == "auto" || crate::ui::theme::Theme::available().contains(&key.as_str());
            if !valid {
                bail!("unknown theme '{name}'; run `palicode theme list`");
            }
            let previous = std::fs::read_to_string(path).unwrap_or_default();
            let updated = set_theme_in_text(&previous, &key);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("cannot create {}", parent.display()))?;
            }
            std::fs::write(path, updated)
                .with_context(|| format!("cannot write {}", path.display()))?;
            println!("theme = \"{key}\"");
        }
    }
    Ok(())
}

/// Update `[general] theme` without rewriting comments or unrelated keys.
fn set_theme_in_text(text: &str, name: &str) -> String {
    let crlf = text.contains("\r\n");
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let mut section = String::new();
    let mut general_header: Option<usize> = None;
    let mut replaced = false;
    for (index, line) in lines.iter_mut().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed[1..trimmed.len() - 1].trim().to_ascii_lowercase();
            if section == "general" {
                general_header = Some(index);
            }
            continue;
        }
        if section == "general"
            && !replaced
            && let Some(updated) = replace_theme_assignment(line, name)
        {
            *line = updated;
            replaced = true;
        }
    }
    if !replaced {
        let assignment = format!("theme = \"{name}\"");
        match general_header {
            Some(index) => lines.insert(index + 1, assignment),
            None => {
                if !lines.is_empty() {
                    lines.push(String::new());
                }
                lines.push("[general]".to_string());
                lines.push(assignment);
            }
        }
    }
    let separator = if crlf { "\r\n" } else { "\n" };
    let mut out = lines.join(separator);
    out.push_str(separator);
    out
}

/// Replace the quoted value of an active `theme = "..."` line, keeping any
/// trailing comment and the original spacing around `=`.
fn replace_theme_assignment(line: &str, name: &str) -> Option<String> {
    let (head, rest) = line.split_once('=')?;
    if head.trim() != "theme" {
        return None;
    }
    let open = rest.find('"')?;
    let close = rest[open + 1..].find('"')? + open + 1;
    let mut out = String::new();
    out.push_str(head);
    out.push('=');
    out.push_str(&rest[..=open]);
    out.push_str(name);
    out.push_str(&rest[close..]);
    Some(out)
}

fn handle_config(config: &Config, path: &Path, init: bool, force: bool, show: bool) -> Result<()> {
    if init {
        let written = Config::init(path, force)?;
        println!("wrote example config to {}", written.display());
        if !show {
            return Ok(());
        }
    }

    let exists = path.is_file();
    if exists {
        println!("# config: {}", path.display());
    } else {
        println!("# config: {} (not found; using defaults)", path.display());
    }
    print!("{}", config.to_toml()?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{mask_key, set_theme_in_text};

    #[test]
    fn masks_secrets_without_revealing_the_middle() {
        assert_eq!(mask_key("sk-test-1234567890"), "sk-t…7890");
        assert_eq!(mask_key("short"), "••••");
        assert!(!mask_key("sk-test-1234567890").contains("123456"));
    }

    #[test]
    fn theme_update_replaces_only_the_active_general_key() {
        let text =
            "[general]\n# theme = \"old\"\ntheme = \"mono-dark\"  # keep me\nmodel = \"x\"\n";
        let updated = set_theme_in_text(text, "dracula");
        assert!(updated.contains("# theme = \"old\""));
        assert!(updated.contains("theme = \"dracula\"  # keep me"));
        assert!(updated.contains("model = \"x\""));
    }

    #[test]
    fn theme_update_inserts_into_an_existing_general_section() {
        let text = "[general]\nmodel = \"x\"\n\n[tui]\nmouse = true\n";
        let updated = set_theme_in_text(text, "gruvbox");
        assert!(updated.contains("[general]\ntheme = \"gruvbox\"\nmodel = \"x\""));
        assert!(updated.contains("[tui]\nmouse = true"));
    }

    #[test]
    fn theme_update_appends_a_general_section_when_missing() {
        let updated = set_theme_in_text("[tui]\nmouse = true\n", "tokyo-night");
        assert!(updated.contains("[tui]\nmouse = true"));
        assert!(updated.contains("[general]\ntheme = \"tokyo-night\""));
    }
}
