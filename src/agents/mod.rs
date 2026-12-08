//! Custom agent definitions from `.palicode/agents/*.md` and the user agents
//! directory.

use crate::config::{ApprovalMode, PolicyRule};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct AgentDefinition {
    pub name: String,
    pub description: String,
    pub tools: Vec<String>,
    pub model: Option<String>,
    pub prompt: String,
    pub source: AgentSource,
    /// Primary agents are selectable with Tab / `--agent`; subagents are
    /// delegatable through the `task` tool.
    pub mode: AgentMode,
    /// Tools explicitly denied for this agent.
    pub deny: Vec<String>,
    /// Approval mode applied while this agent is active.
    pub approval: Option<ApprovalMode>,
    /// Deny file edits for this agent unless the target is in `write_allow`.
    /// This mirrors OpenCode's plan policy: editing is blocked, shell and
    /// other tools keep following the normal permission rules.
    pub deny_edits: bool,
    /// Paths the agent may write even when edits are denied (exact matches).
    pub write_allow: Vec<String>,
    /// Coarse tool capability. `deny` and `tools` still apply on top.
    pub capability: AgentCapability,
    /// Optional nesting/step budgets for delegated runs.
    pub max_depth: Option<usize>,
    pub max_steps: Option<usize>,
    /// Start delegated runs in the background by default.
    pub background: bool,
    /// Agent-scoped policy rules, loaded from `[agents.<name>]`.
    pub policy: Vec<PolicyRule>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentCapability {
    ReadOnly,
    ReadWrite,
    Execute,
    #[default]
    All,
}

impl AgentCapability {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "read-only" | "readonly" | "read" | "research" => Some(Self::ReadOnly),
            "read-write" | "readwrite" | "edit" | "writer" => Some(Self::ReadWrite),
            "execute" | "exec" | "shell" => Some(Self::Execute),
            "all" | "full" | "*" => Some(Self::All),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::ReadWrite => "read-write",
            Self::Execute => "execute",
            Self::All => "all",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentMode {
    /// Delegate-only agent, hidden from the primary cycle.
    #[default]
    Subagent,
    /// Selectable with Tab, the `/agent` command, and `--agent`.
    Primary,
}

impl AgentMode {
    pub fn label(self) -> &'static str {
        match self {
            AgentMode::Primary => "primary",
            AgentMode::Subagent => "subagent",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "primary" | "main" | "build" => Some(AgentMode::Primary),
            "subagent" | "sub" | "delegate" => Some(AgentMode::Subagent),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSource {
    BuiltIn,
    /// Claude Code / Grok / Cursor user-level agent.
    UserCompat,
    User,
    Plugin,
    /// Claude Code / Grok / Cursor project-level agent.
    ProjectCompat,
    Project,
}

impl AgentSource {
    fn priority(self) -> u8 {
        match self {
            AgentSource::BuiltIn => 0,
            AgentSource::UserCompat => 1,
            AgentSource::User => 2,
            AgentSource::Plugin => 3,
            AgentSource::ProjectCompat => 4,
            AgentSource::Project => 5,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AgentRegistry {
    agents: BTreeMap<String, AgentDefinition>,
    pub warnings: Vec<String>,
}

impl AgentRegistry {
    pub fn load(cwd: &Path, trusted: bool) -> Self {
        let mut registry = Self::default();
        registry.insert_builtins();
        for dir in crate::compat::user_dirs("agents") {
            registry.load_dir(&dir, AgentSource::UserCompat);
        }
        if let Some(user) = user_agents_dir() {
            registry.load_dir(&user, AgentSource::User);
        }
        if trusted {
            for dir in crate::compat::project_dirs(cwd, "agents") {
                registry.load_dir(&dir, AgentSource::ProjectCompat);
            }
            let plugins = crate::plugins::PluginRegistry::load(cwd, true);
            for path in plugins.agent_paths() {
                registry.load_path(&path, AgentSource::Plugin);
            }
            registry.load_dir(&cwd.join(".palicode").join("agents"), AgentSource::Project);
        }
        registry
    }

    fn insert_builtins(&mut self) {
        for agent in builtin_agents() {
            self.agents.insert(agent.name.clone(), agent);
        }
    }

    fn load_path(&mut self, path: &Path, source: AgentSource) {
        if path.is_dir() {
            self.load_dir(path, source);
        } else if path.is_file()
            && path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
        {
            self.insert_path(path, source);
        }
    }

    fn load_dir(&mut self, dir: &Path, source: AgentSource) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
            })
            .collect();
        paths.sort();
        for path in paths {
            self.insert_path(&path, source);
        }
    }

    fn insert_path(&mut self, path: &Path, source: AgentSource) {
        match parse_agent(path, source) {
            Ok(agent) => {
                let replace = self
                    .agents
                    .get(&agent.name)
                    .is_none_or(|existing| source.priority() >= existing.source.priority());
                if replace {
                    self.agents.insert(agent.name.clone(), agent);
                }
            }
            Err(err) => self.warnings.push(format!("{}: {err:#}", path.display())),
        }
    }

    pub fn get(&self, name: &str) -> Option<&AgentDefinition> {
        self.agents.get(name)
    }

    /// Primary agents in stable name order.
    pub fn primary_agents(&self) -> Vec<&AgentDefinition> {
        self.agents
            .values()
            .filter(|agent| agent.mode == AgentMode::Primary)
            .collect()
    }

    /// Delegate-only agents (the ones advertised to the `task` tool).
    pub fn subagents(&self) -> Vec<&AgentDefinition> {
        self.agents
            .values()
            .filter(|agent| agent.mode == AgentMode::Subagent)
            .collect()
    }

    /// Next primary agent name, wrapping around.
    pub fn next_primary(&self, current: &str, forward: bool) -> Option<String> {
        let primaries = self.primary_agents();
        if primaries.is_empty() {
            return None;
        }
        let index = primaries
            .iter()
            .position(|agent| agent.name == current)
            .unwrap_or(0);
        let next = if forward {
            (index + 1) % primaries.len()
        } else {
            (index + primaries.len() - 1) % primaries.len()
        };
        Some(primaries[next].name.clone())
    }

    /// The primary used when none is selected.
    pub fn default_primary(&self) -> Option<&AgentDefinition> {
        self.get("build")
            .or_else(|| self.primary_agents().first().copied())
    }

    pub fn prompt_index(&self) -> String {
        let subagents = self.subagents();
        if subagents.is_empty() {
            return String::new();
        }
        let mut lines = vec!["<agents>".to_string()];
        for agent in subagents {
            let tools = if agent.tools.is_empty() {
                "default".to_string()
            } else {
                agent.tools.join(", ")
            };
            lines.push(format!(
                "- {}: {} (tools: {tools})",
                agent.name, agent.description
            ));
        }
        lines.push("Delegate with task(agent=\"name\", prompt=\"...\").".to_string());
        lines.push("</agents>".to_string());
        lines.join("\n")
    }

    pub fn summary(&self) -> String {
        if self.agents.is_empty() {
            return "No custom agents.".to_string();
        }
        let mut lines = Vec::new();
        for agent in self.agents.values() {
            let source = match agent.source {
                AgentSource::Project => "project",
                AgentSource::ProjectCompat => "project-compat",
                AgentSource::Plugin => "plugin",
                AgentSource::User => "user",
                AgentSource::UserCompat => "user-compat",
                AgentSource::BuiltIn => "built-in",
            };
            lines.push(format!(
                "{:<18} [{} {}] tools={} model={} {}",
                agent.name,
                source,
                agent.mode.label(),
                if agent.tools.is_empty() {
                    "default".to_string()
                } else {
                    agent.tools.join(",")
                },
                agent.model.as_deref().unwrap_or("default"),
                agent.description
            ));
        }
        lines.extend(
            self.warnings
                .iter()
                .map(|warning| format!("warning: {warning}")),
        );
        lines.join("\n")
    }
}

fn builtin_agents() -> Vec<AgentDefinition> {
    vec![
        AgentDefinition {
            name: "build".to_string(),
            description: "Make changes: edit files, run commands, and verify.".to_string(),
            tools: Vec::new(),
            model: None,
            prompt: include_str!("prompts/build.md").to_string(),
            source: AgentSource::BuiltIn,
            mode: AgentMode::Primary,
            deny: Vec::new(),
            approval: None,
            deny_edits: false,
            write_allow: Vec::new(),
            capability: AgentCapability::All,
            max_depth: None,
            max_steps: None,
            background: false,
            policy: Vec::new(),
        },
        AgentDefinition {
            name: "plan".to_string(),
            description:
                "Research and plan a task without editing project files. Edits are limited to \
                 .palicode/PLAN.md."
                    .to_string(),
            // Same tools as build. OpenCode's plan agent also keeps the full
            // toolset and relies on permissions instead of hiding tools.
            tools: Vec::new(),
            model: None,
            prompt: include_str!("prompts/plan.md").to_string(),
            source: AgentSource::BuiltIn,
            mode: AgentMode::Primary,
            deny: Vec::new(),
            approval: None,
            deny_edits: true,
            write_allow: vec![".palicode/PLAN.md".to_string()],
            capability: AgentCapability::All,
            max_depth: None,
            max_steps: None,
            background: false,
            policy: Vec::new(),
        },
        AgentDefinition {
            name: "explore".to_string(),
            description: "Read-only research subagent: locate code, map call sites, and report \
                 path:line findings. Delegate read-only investigation here to keep the \
                 primary context small."
                .to_string(),
            tools: Vec::new(),
            model: None,
            prompt: include_str!("prompts/explore.md").to_string(),
            source: AgentSource::BuiltIn,
            mode: AgentMode::Subagent,
            deny: Vec::new(),
            approval: None,
            deny_edits: false,
            write_allow: Vec::new(),
            capability: AgentCapability::ReadOnly,
            max_depth: Some(0),
            max_steps: None,
            background: false,
            policy: Vec::new(),
        },
        AgentDefinition {
            name: "general".to_string(),
            description:
                "Full-toolset delegated agent: implements a self-contained task end-to-end \
                 and verifies it. Runs with the parent's approval rules; pair with \
                 worktree=true for isolated changes."
                    .to_string(),
            tools: vec!["*".to_string()],
            model: None,
            prompt: include_str!("prompts/general.md").to_string(),
            source: AgentSource::BuiltIn,
            mode: AgentMode::Subagent,
            deny: Vec::new(),
            approval: None,
            deny_edits: false,
            write_allow: Vec::new(),
            capability: AgentCapability::All,
            max_depth: None,
            max_steps: None,
            background: false,
            policy: Vec::new(),
        },
    ]
}

/// The role prompt used when a `task` delegation names no agent definition.
/// The markdown lives in `prompts/subagent_default.md` with a `{cwd}`
/// placeholder so it stays diffable with the other built-in prompts.
pub fn default_subagent_prompt(cwd: &Path) -> String {
    include_str!("prompts/subagent_default.md")
        .replace("{cwd}", &cwd.display().to_string())
        .trim()
        .to_string()
}

fn parse_agent(path: &Path, source: AgentSource) -> Result<AgentDefinition> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read agent {}", path.display()))?;
    let (front, body) = split_frontmatter(&text);
    let fields = front.map(parse_frontmatter).unwrap_or_default();
    let name = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .context("agent file has no name")?
        .to_string();
    let description = fields
        .get("description")
        .and_then(|values| values.first())
        .cloned()
        .unwrap_or_else(|| format!("Agent {name}"));
    let tools = fields
        .get("tools")
        .or_else(|| fields.get("allowed-tools"))
        .or_else(|| fields.get("allowed_tools"))
        .map(|values| {
            values
                .iter()
                .flat_map(|value| value.split(','))
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let model = fields
        .get("model")
        .and_then(|values| values.first())
        .cloned()
        .filter(|model| !model.is_empty());
    let mode = fields
        .get("mode")
        .and_then(|values| values.first())
        .and_then(|value| AgentMode::parse(value))
        .unwrap_or(AgentMode::Subagent);
    let deny = fields
        .get("deny")
        .map(|values| {
            values
                .iter()
                .flat_map(|value| value.split(','))
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let approval = fields
        .get("approval")
        .and_then(|values| values.first())
        .and_then(|value| ApprovalMode::parse(value));
    let deny_edits = fields
        .get("deny_edits")
        .or_else(|| fields.get("deny-edits"))
        .and_then(|values| values.first())
        .and_then(|value| parse_bool(value))
        .unwrap_or(false);
    let write_allow = fields
        .get("write_allow")
        .or_else(|| fields.get("write-allow"))
        .map(|values| {
            values
                .iter()
                .flat_map(|value| value.split(','))
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let capability = fields
        .get("capability")
        .and_then(|values| values.first())
        .and_then(|value| AgentCapability::parse(value))
        .unwrap_or_default();
    let max_depth = fields
        .get("max_depth")
        .or_else(|| fields.get("max-depth"))
        .and_then(|values| values.first())
        .and_then(|value| value.trim().parse::<usize>().ok());
    let max_steps = fields
        .get("max_steps")
        .or_else(|| fields.get("max-steps"))
        .and_then(|values| values.first())
        .and_then(|value| value.trim().parse::<usize>().ok());
    let background = fields
        .get("background")
        .and_then(|values| values.first())
        .is_some_and(|value| matches!(value.to_ascii_lowercase().as_str(), "true" | "yes" | "1"));
    let prompt = fields
        .get("prompt")
        .and_then(|values| values.first())
        .cloned()
        .filter(|prompt| !prompt.trim().is_empty())
        .unwrap_or_else(|| body.trim().to_string());
    if prompt.trim().is_empty() {
        anyhow::bail!("agent prompt must not be empty");
    }
    Ok(AgentDefinition {
        name,
        description,
        tools,
        model,
        prompt,
        source,
        mode,
        deny,
        approval,
        deny_edits,
        write_allow,
        capability,
        max_depth,
        max_steps,
        background,
        policy: Vec::new(),
    })
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

fn user_agents_dir() -> Option<PathBuf> {
    let base = dirs::config_dir()?;
    Some(base.join(crate::config::APP_NAME).join("agents"))
}

fn split_frontmatter(text: &str) -> (Option<&str>, &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if let Some(rest) = text.strip_prefix("---")
        && let Some(end) = rest.find("\n---")
    {
        let front = rest[..end].trim_start_matches(['\r', '\n']);
        return (
            Some(front),
            rest[end + 4..].trim_start_matches(['\r', '\n']),
        );
    }
    (None, text)
}

fn parse_frontmatter(front: &str) -> BTreeMap<String, Vec<String>> {
    let mut fields: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in front.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(item) = trimmed.strip_prefix("- ") {
            if let Some(key) = &current {
                fields
                    .entry(key.clone())
                    .or_default()
                    .push(unquote(item.trim()));
            }
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        if value.is_empty() {
            current = Some(key);
            continue;
        }
        current = None;
        let values = if value.starts_with('[') && value.ends_with(']') {
            value[1..value.len() - 1]
                .split(',')
                .map(|item| unquote(item.trim()))
                .filter(|item| !item.is_empty())
                .collect()
        } else {
            vec![unquote(value)]
        };
        fields.insert(key, values);
    }
    fields
}

fn unquote(value: &str) -> String {
    value
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn loads_reviewer_agent_definition() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".palicode/agents")).unwrap();
        std::fs::write(
            dir.path().join(".palicode/agents/reviewer.md"),
            "---\ndescription: Review changes\ntools: [read_file, grep, git_diff]\nmodel: fast\n---\nYou are a strict reviewer. Report concrete issues.",
        )
        .unwrap();
        let registry = AgentRegistry::load(dir.path(), true);
        let agent = registry.get("reviewer").unwrap();
        assert_eq!(agent.model.as_deref(), Some("fast"));
        assert_eq!(agent.tools, vec!["read_file", "grep", "git_diff"]);
        assert!(agent.prompt.contains("strict reviewer"));
        assert!(registry.prompt_index().contains("reviewer"));
        assert!(
            AgentRegistry::load(dir.path(), false)
                .get("reviewer")
                .is_none()
        );
    }

    #[test]
    fn loads_claude_project_agents_after_trust() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".claude/agents")).unwrap();
        std::fs::write(
            dir.path().join(".claude/agents/reviewer.md"),
            "---\ndescription: Review changes\ntools: [read_file, grep]\n---\nYou review code.",
        )
        .unwrap();
        let registry = AgentRegistry::load(dir.path(), true);
        let agent = registry.get("reviewer").unwrap();
        assert_eq!(agent.source, AgentSource::ProjectCompat);
        assert!(
            AgentRegistry::load(dir.path(), false)
                .get("reviewer")
                .is_none()
        );
    }

    #[test]
    fn builtins_include_build_and_plan() {
        let dir = tempdir().unwrap();
        let registry = AgentRegistry::load(dir.path(), true);
        let primaries = registry.primary_agents();
        let names: Vec<&str> = primaries.iter().map(|agent| agent.name.as_str()).collect();
        assert!(names.contains(&"build"));
        assert!(names.contains(&"plan"));
        let plan = registry.get("plan").unwrap();
        assert_eq!(plan.mode, AgentMode::Primary);
        assert_eq!(plan.approval, None);
        assert!(plan.tools.is_empty(), "plan should use the full toolset");
        assert!(plan.deny_edits);
        assert_eq!(plan.write_allow, vec![".palicode/PLAN.md"]);
        assert!(!registry.prompt_index().contains("build"));
    }

    #[test]
    fn builtins_include_explore_and_general_subagents() {
        let dir = tempdir().unwrap();
        let registry = AgentRegistry::load(dir.path(), true);
        let subagents: Vec<&str> = registry
            .subagents()
            .iter()
            .map(|agent| agent.name.as_str())
            .collect();
        assert!(subagents.contains(&"explore"), "subagents: {subagents:?}");
        assert!(subagents.contains(&"general"), "subagents: {subagents:?}");
        let explore = registry.get("explore").unwrap();
        assert_eq!(explore.capability, AgentCapability::ReadOnly);
        assert!(explore.tools.is_empty());
        assert_eq!(explore.max_depth, Some(0), "explore cannot delegate");
        let general = registry.get("general").unwrap();
        assert_eq!(general.tools, vec!["*"]);
        assert_eq!(general.capability, AgentCapability::All);
        // The delegation index advertises both so the parent model can pick.
        let index = registry.prompt_index();
        assert!(index.contains("explore"));
        assert!(index.contains("general"));
        assert!(index.contains("task(agent="));
    }

    #[test]
    fn project_files_override_builtins() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".palicode/agents")).unwrap();
        std::fs::write(
            dir.path().join(".palicode/agents/build.md"),
            "---\nmode: primary\ndescription: Custom build\n---\nCustom build prompt.",
        )
        .unwrap();
        let registry = AgentRegistry::load(dir.path(), true);
        let build = registry.get("build").unwrap();
        assert_eq!(build.description, "Custom build");
        assert_eq!(build.source, AgentSource::Project);
    }

    #[test]
    fn parses_primary_agent_fields() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".palicode/agents")).unwrap();
        std::fs::write(
            dir.path().join(".palicode/agents/reviewer.md"),
            "---\nmode: primary\ndeny: [run_shell, write_file]\napproval: plan\nwrite_allow: [.palicode/review.md]\n---\nReview the diff.",
        )
        .unwrap();
        let registry = AgentRegistry::load(dir.path(), true);
        let agent = registry.get("reviewer").unwrap();
        assert_eq!(agent.mode, AgentMode::Primary);
        assert_eq!(agent.deny, vec!["run_shell", "write_file"]);
        assert_eq!(agent.approval, Some(ApprovalMode::Plan));
        assert_eq!(agent.write_allow, vec![".palicode/review.md"]);
        assert_eq!(
            registry.next_primary("build", true).as_deref(),
            Some("plan")
        );
        assert_eq!(
            registry.next_primary("plan", false).as_deref(),
            Some("build")
        );
    }
}
