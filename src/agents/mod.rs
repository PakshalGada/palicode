//! Custom agent definitions from `.palicode/agents/*.md` and the user agents
//! directory.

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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSource {
    Project,
    Plugin,
    User,
}

impl AgentSource {
    fn priority(self) -> u8 {
        match self {
            AgentSource::User => 0,
            AgentSource::Plugin => 1,
            AgentSource::Project => 2,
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
        if let Some(user) = user_agents_dir() {
            registry.load_dir(&user, AgentSource::User);
        }
        if trusted {
            let plugins = crate::plugins::PluginRegistry::load(cwd, true);
            for path in plugins.agent_paths() {
                registry.load_path(&path, AgentSource::Plugin);
            }
            registry.load_dir(&cwd.join(".palicode").join("agents"), AgentSource::Project);
        }
        registry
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

    pub fn prompt_index(&self) -> String {
        if self.agents.is_empty() {
            return String::new();
        }
        let mut lines = vec!["<agents>".to_string()];
        for agent in self.agents.values() {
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
                AgentSource::Plugin => "plugin",
                AgentSource::User => "user",
            };
            lines.push(format!(
                "{:<18} [{}] tools={} model={} {}",
                agent.name,
                source,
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
    })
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
}
