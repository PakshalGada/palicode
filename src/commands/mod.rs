//! Custom slash commands loaded from `.palicode/commands/*.md` and the user
//! command directory.
//!
//! A command body supports `$ARGUMENTS`, `$1`..`$9`, `` !`shell` ``, and
//! `@file` expansion. Frontmatter can declare a description and a one-turn
//! `allowed-tools` list.

use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_EXPANSION_BYTES: usize = 200 * 1024;

#[derive(Debug, Clone)]
pub struct CustomCommand {
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
    pub allowed_tools: Vec<String>,
    /// Optional agent definition this command runs as.
    pub agent: Option<String>,
    /// Optional model override for the expanded turn.
    pub model: Option<String>,
    /// Run the command in a child session and report back.
    pub subagent: bool,
    pub body: String,
    pub source: CommandSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandSource {
    /// Claude Code / Grok / Cursor user-level command.
    UserCompat,
    User,
    Plugin,
    /// Claude Code / Grok / Cursor project-level command.
    ProjectCompat,
    Project,
}

impl CommandSource {
    fn priority(self) -> u8 {
        match self {
            CommandSource::UserCompat => 0,
            CommandSource::User => 1,
            CommandSource::Plugin => 2,
            CommandSource::ProjectCompat => 3,
            CommandSource::Project => 4,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CommandRegistry {
    commands: BTreeMap<String, CustomCommand>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ExpandedCommand {
    pub prompt: String,
    pub allowed_tools: Vec<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub subagent: bool,
}

impl CommandRegistry {
    pub fn load(cwd: &Path, trusted: bool) -> Self {
        let mut registry = Self::default();
        for dir in crate::compat::user_dirs("commands") {
            registry.load_dir(&dir, CommandSource::UserCompat);
        }
        if let Some(user) = user_command_dir() {
            registry.load_dir(&user, CommandSource::User);
        }
        if trusted {
            for dir in crate::compat::project_dirs(cwd, "commands") {
                registry.load_dir(&dir, CommandSource::ProjectCompat);
            }
            // Plugin contributions sit between user defaults and project files,
            // so an explicit project command always wins.
            let plugins = crate::plugins::PluginRegistry::load(cwd, true);
            for path in plugins.command_paths() {
                registry.load_path(&path, CommandSource::Plugin);
            }
            registry.load_dir(
                &cwd.join(".palicode").join("commands"),
                CommandSource::Project,
            );
        }
        registry
    }

    fn load_path(&mut self, path: &Path, source: CommandSource) {
        if path.is_dir() {
            self.load_dir(path, source);
        } else if path.is_file()
            && path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
        {
            self.insert_path(path, source, None);
        }
    }

    fn load_dir(&mut self, dir: &Path, source: CommandSource) {
        self.load_dir_from(dir, dir, source);
    }

    fn load_dir_from(&mut self, root: &Path, dir: &Path, source: CommandSource) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                self.load_dir_from(root, &path, source);
            } else if path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
            {
                let name = path
                    .strip_prefix(root)
                    .ok()
                    .map(|relative| {
                        relative
                            .with_extension("")
                            .to_string_lossy()
                            .replace('\\', "/")
                    })
                    .filter(|name| !name.is_empty());
                self.insert_path(&path, source, name.as_deref());
            }
        }
    }

    fn insert_path(&mut self, path: &Path, source: CommandSource, name: Option<&str>) {
        match parse_command(path, source, name) {
            Ok(command) => {
                let replace = self
                    .commands
                    .get(&command.name)
                    .is_none_or(|existing| source.priority() >= existing.source.priority());
                if replace {
                    self.commands.insert(command.name.clone(), command);
                }
            }
            Err(err) => self.warnings.push(format!("{}: {err:#}", path.display())),
        }
    }

    pub fn get(&self, name: &str) -> Option<&CustomCommand> {
        self.commands.get(
            name.trim_start_matches('/')
                .split_whitespace()
                .next()
                .unwrap_or(""),
        )
    }

    pub fn list(&self) -> impl Iterator<Item = &CustomCommand> {
        self.commands.values()
    }

    pub fn summary(&self) -> String {
        if self.commands.is_empty() {
            return "No custom commands.".to_string();
        }
        let mut lines = Vec::new();
        for command in self.commands.values() {
            let source = match command.source {
                CommandSource::Project => "project",
                CommandSource::ProjectCompat => "project-compat",
                CommandSource::Plugin => "plugin",
                CommandSource::User => "user",
                CommandSource::UserCompat => "user-compat",
            };
            let hint = command
                .argument_hint
                .as_deref()
                .map(|hint| format!(" {hint}"))
                .unwrap_or_default();
            lines.push(format!(
                "/{:<18} [{}] {}{}",
                command.name, source, command.description, hint
            ));
        }
        lines.extend(
            self.warnings
                .iter()
                .map(|warning| format!("warning: {warning}")),
        );
        lines.join("\n")
    }

    /// Split `/name rest` into a command lookup, returning the command and arguments.
    pub fn lookup(&self, input: &str) -> Option<(&CustomCommand, String)> {
        let input = input.trim();
        let input = input.strip_prefix('/')?;
        let mut parts = input.splitn(2, char::is_whitespace);
        let name = parts.next()?;
        let arguments = parts.next().unwrap_or("").trim().to_string();
        self.commands.get(name).map(|command| (command, arguments))
    }

    /// Expand placeholders and return the prompt plus one-turn allowed tools.
    pub async fn expand(
        &self,
        command: &CustomCommand,
        arguments: &str,
        cwd: &Path,
        shell: &str,
    ) -> Result<ExpandedCommand> {
        let mut prompt = command.body.clone();
        let positional: Vec<&str> = arguments.split_whitespace().collect();
        for index in (1..=9).rev() {
            let value = positional.get(index - 1).copied().unwrap_or("");
            prompt = prompt.replace(&format!("${index}"), value);
        }
        prompt = prompt.replace("$ARGUMENTS", arguments);
        prompt = expand_shell(&prompt, cwd, shell).await?;
        prompt = expand_files(&prompt, cwd)?;
        if prompt.len() > MAX_EXPANSION_BYTES {
            bail!(
                "custom command /{} expanded to {} bytes (limit {MAX_EXPANSION_BYTES})",
                command.name,
                prompt.len()
            );
        }
        Ok(ExpandedCommand {
            prompt,
            allowed_tools: command.allowed_tools.clone(),
            agent: command.agent.clone(),
            model: command.model.clone(),
            subagent: command.subagent,
        })
    }
}

fn parse_command(path: &Path, source: CommandSource, name: Option<&str>) -> Result<CustomCommand> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read command {}", path.display()))?;
    let (front, body) = split_frontmatter(&text);
    let fields = front.map(parse_frontmatter).unwrap_or_default();
    let name = name
        .map(str::to_string)
        .or_else(|| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_string)
        })
        .context("command file has no name")?;
    let description = fields
        .get("description")
        .and_then(|values| values.first())
        .cloned()
        .unwrap_or_else(|| format!("Custom command /{name}"));
    let argument_hint = fields
        .get("argument-hint")
        .or_else(|| fields.get("argument_hint"))
        .and_then(|values| values.first())
        .cloned();
    let allowed_tools = fields
        .get("allowed-tools")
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
    let agent = fields
        .get("agent")
        .and_then(|values| values.first())
        .cloned()
        .filter(|value| !value.trim().is_empty());
    let model = fields
        .get("model")
        .and_then(|values| values.first())
        .cloned()
        .filter(|value| !value.trim().is_empty());
    let subagent = fields
        .get("subagent")
        .and_then(|values| values.first())
        .is_some_and(|value| matches!(value.to_ascii_lowercase().as_str(), "true" | "yes" | "1"));
    Ok(CustomCommand {
        name,
        description,
        argument_hint,
        allowed_tools,
        agent,
        model,
        subagent,
        body: body.trim().to_string(),
        source,
    })
}

async fn expand_shell(text: &str, cwd: &Path, shell: &str) -> Result<String> {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("!`") {
        output.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('`') else {
            output.push_str(&rest[start..]);
            return Ok(output);
        };
        let command = &after[..end];
        let result =
            crate::tools::shell_state::run_capture(shell, command, cwd, Duration::from_secs(30))
                .await
                .with_context(|| format!("command expansion failed for !`{command}`"))?;
        output.push_str(result.0.trim_end());
        rest = &after[end + 1..];
    }
    output.push_str(rest);
    Ok(output)
}

fn expand_files(text: &str, cwd: &Path) -> Result<String> {
    let mut output = String::with_capacity(text.len());
    let mut in_fence = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            output.push_str(line);
            output.push('\n');
            continue;
        }
        if in_fence {
            output.push_str(line);
            output.push('\n');
            continue;
        }
        let mut replaced = line.to_string();
        for token in file_tokens(line) {
            let path = cwd.join(&token);
            let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
            if !canonical.starts_with(cwd) || !canonical.is_file() {
                continue;
            }
            let bytes =
                std::fs::read(&canonical).with_context(|| format!("cannot read @{}", token))?;
            if bytes.len() > MAX_EXPANSION_BYTES {
                continue;
            }
            let content = String::from_utf8_lossy(&bytes);
            replaced = replaced.replace(
                &format!("@{token}"),
                &format!("```\n{}\n```", content.trim_end()),
            );
        }
        output.push_str(&replaced);
        output.push('\n');
    }
    Ok(output)
}

fn file_tokens(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut rest = line;
    while let Some(index) = rest.find('@') {
        if index > 0
            && !rest[..index].chars().last().is_some_and(|ch| {
                ch.is_whitespace() || ch == '(' || ch == '[' || ch == '=' || ch == ':'
            })
        {
            rest = &rest[index + 1..];
            continue;
        }
        let after = &rest[index + 1..];
        let token: String = after
            .chars()
            .take_while(|ch| !ch.is_whitespace() && !matches!(ch, ')' | ']' | ',' | ';'))
            .collect();
        if !token.is_empty() && (token.contains('/') || token.contains('.')) {
            tokens.push(token);
        }
        rest = after;
    }
    tokens
}

fn user_command_dir() -> Option<PathBuf> {
    let base = dirs::config_dir()?;
    Some(base.join(crate::config::APP_NAME).join("commands"))
}

fn split_frontmatter(text: &str) -> (Option<&str>, &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if let Some(rest) = text.strip_prefix("---")
        && let Some(end) = rest.find("\n---")
    {
        let front = rest[..end].trim_start_matches(['\r', '\n']);
        let body_start = end + 4;
        return (
            Some(front),
            rest[body_start..].trim_start_matches(['\r', '\n']),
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

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn loads_project_commands_and_frontmatter() {
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(".palicode/commands/deploy.md"),
            "---\ndescription: Deploy an environment\nargument-hint: <env>\nallowed-tools:\n  - run_shell\n  - read_file\n---\nDeploy $1 with $ARGUMENTS",
        );
        let registry = CommandRegistry::load(dir.path(), true);
        let command = registry.get("deploy").unwrap();
        assert_eq!(command.description, "Deploy an environment");
        assert_eq!(command.allowed_tools, vec!["run_shell", "read_file"]);
        let (_, args) = registry.lookup("/deploy staging").unwrap();
        assert_eq!(args, "staging");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn expands_arguments_shell_and_files() {
        let dir = tempdir().unwrap();
        write(&dir.path().join("notes.txt"), "NOTE-CONTENT");
        write(
            &dir.path().join(".palicode/commands/deploy.md"),
            "---\ndescription: Deploy\nallowed-tools: [run_shell]\n---\nEnv=$1 all=$ARGUMENTS notes=@notes.txt shell=!`printf BUILT`",
        );
        let registry = CommandRegistry::load(dir.path(), true);
        let command = registry.get("deploy").unwrap();
        let expanded = registry
            .expand(command, "staging", dir.path(), "/bin/sh")
            .await
            .unwrap();
        assert!(!expanded.prompt.starts_with("---"));
        assert!(!expanded.prompt.contains("description:"));
        assert!(expanded.prompt.contains("Env=staging"));
        assert!(expanded.prompt.contains("all=staging"));
        assert!(expanded.prompt.contains("NOTE-CONTENT"));
        assert!(expanded.prompt.contains("BUILT"));
        assert_eq!(expanded.allowed_tools, vec!["run_shell"]);
    }

    #[test]
    fn loads_nested_claude_commands_after_trust() {
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(".claude/commands/team/review.md"),
            "---\ndescription: Team review\nagent: reviewer\nmodel: fast\nsubagent: true\n---\nReview $ARGUMENTS",
        );
        let registry = CommandRegistry::load(dir.path(), true);
        let command = registry.get("team/review").unwrap();
        assert_eq!(command.source, CommandSource::ProjectCompat);
        assert_eq!(command.agent.as_deref(), Some("reviewer"));
        assert_eq!(command.model.as_deref(), Some("fast"));
        assert!(command.subagent);
        let (_, args) = registry.lookup("/team/review src/lib.rs").unwrap();
        assert_eq!(args, "src/lib.rs");
        assert!(
            CommandRegistry::load(dir.path(), false)
                .get("team/review")
                .is_none()
        );
    }

    #[test]
    fn project_commands_are_gated_by_trust() {
        let dir = tempdir().unwrap();
        write(&dir.path().join(".palicode/commands/deploy.md"), "Deploy");
        assert!(
            CommandRegistry::load(dir.path(), false)
                .get("deploy")
                .is_none()
        );
        assert!(
            CommandRegistry::load(dir.path(), true)
                .get("deploy")
                .is_some()
        );
    }
}
