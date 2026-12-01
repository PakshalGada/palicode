//! Reusable skills loaded from `.palicode/skills/<name>/SKILL.md` and the user
//! skills directory.
//!
//! Skills can be invoked by the model through the `skill` tool or directly with
//! `/<skill-name>`.

pub mod starters;
pub mod telemetry;

use crate::tools::{SkillActivation, Tool, ToolContext, ToolOutput, required_str, schema_object};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillContext {
    Inline,
    Fork,
}

#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub when_to_use: Option<String>,
    pub allowed_tools: Vec<String>,
    pub model: Option<String>,
    pub context: SkillContext,
    pub body: String,
    pub source: SkillSource,
    /// Schema version (1 for legacy SKILL.md, 2 for the extended schema).
    pub version: u32,
    pub inputs: Vec<SkillInput>,
    pub requires: Vec<String>,
    pub success_criteria: Vec<String>,
    pub artifacts: Vec<String>,
    pub triggers: Vec<String>,
    pub tests: Vec<SkillTest>,
    pub background: bool,
    /// Directory containing SKILL.md (for fixtures and tests).
    pub dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInput {
    pub name: String,
    pub kind: String,
    pub required: bool,
    pub description: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct SkillTest {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub fixture: Option<String>,
    #[serde(default)]
    pub expected_exit: i32,
}

#[derive(Debug, Default, Deserialize)]
struct TestsFile {
    #[serde(default, rename = "test")]
    tests: Vec<SkillTest>,
}

impl Skill {
    /// Validate the schema. Empty means valid.
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if self.name.trim().is_empty() {
            errors.push("name must not be empty".to_string());
        }
        if self.version > 2 || self.version == 0 {
            errors.push(format!("unsupported schema version {}", self.version));
        }
        if self.version >= 2 {
            if self.description.trim().is_empty() {
                errors.push("v2 skills need a description".to_string());
            }
            if self.body.trim().is_empty() {
                errors.push("v2 skills need instructions in the body".to_string());
            }
            if self.success_criteria.is_empty() {
                errors.push("v2 skills need at least one success_criteria entry".to_string());
            }
            for input in &self.inputs {
                if !matches!(
                    input.kind.as_str(),
                    "string" | "number" | "boolean" | "path" | "enum" | ""
                ) {
                    errors.push(format!(
                        "input '{}' has unknown type '{}'",
                        input.name, input.kind
                    ));
                }
                if input.name.trim().is_empty() {
                    errors.push("input name must not be empty".to_string());
                }
            }
            for test in &self.tests {
                if test.name.trim().is_empty() || test.command.trim().is_empty() {
                    errors.push("tests need a name and command".to_string());
                }
            }
        }
        if self.requires.iter().any(|require| require == &self.name) {
            errors.push("a skill cannot require itself".to_string());
        }
        errors
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillSource {
    /// Claude Code / Grok / Cursor user-level skill.
    UserCompat,
    User,
    Plugin,
    /// Claude Code / Grok / Cursor project-level skill.
    ProjectCompat,
    Project,
}

impl SkillSource {
    fn priority(self) -> u8 {
        match self {
            SkillSource::UserCompat => 0,
            SkillSource::User => 1,
            SkillSource::Plugin => 2,
            SkillSource::ProjectCompat => 3,
            SkillSource::Project => 4,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SkillRegistry {
    skills: BTreeMap<String, Skill>,
    pub warnings: Vec<String>,
}

impl SkillRegistry {
    pub fn load(cwd: &Path, trusted: bool) -> Self {
        let mut registry = Self::default();
        // Compatibility content is loaded first; native palicode content at the
        // same scope wins because it has a higher source priority.
        for dir in crate::compat::user_dirs("skills") {
            registry.load_dir(&dir, SkillSource::UserCompat);
        }
        if let Some(user) = user_skills_dir() {
            registry.load_dir(&user, SkillSource::User);
        }
        if trusted {
            for dir in crate::compat::project_dirs(cwd, "skills") {
                registry.load_dir(&dir, SkillSource::ProjectCompat);
            }
            let plugins = crate::plugins::PluginRegistry::load(cwd, true);
            for path in plugins.skill_paths() {
                registry.load_path(&path, SkillSource::Plugin);
            }
            registry.load_dir(&cwd.join(".palicode").join("skills"), SkillSource::Project);
        }
        registry
    }

    fn load_path(&mut self, path: &Path, source: SkillSource) {
        if path.is_dir() {
            self.load_dir(path, source);
        } else if path.is_file()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("SKILL.md"))
        {
            self.load_file(path, source);
        }
    }

    fn load_dir(&mut self, dir: &Path, source: SkillSource) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                let skill_file = path.join("SKILL.md");
                if skill_file.is_file() {
                    self.load_file(&skill_file, source);
                }
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("SKILL.md"))
                && let Some(parent) = path.parent()
                && parent.file_name().is_some()
            {
                // `<skills>/<name>/SKILL.md`
                self.load_file(&path, source);
            }
        }
    }

    fn load_file(&mut self, path: &Path, source: SkillSource) {
        match parse_skill(path, source) {
            Ok(skill) => {
                let replace = self
                    .skills
                    .get(&skill.name)
                    .is_none_or(|existing| source.priority() >= existing.source.priority());
                if replace {
                    self.skills.insert(skill.name.clone(), skill);
                }
            }
            Err(err) => self.warnings.push(format!("{}: {err:#}", path.display())),
        }
    }

    /// Load every SKILL.md under one directory (tooling and tests).
    pub fn load_from_dir(dir: &Path) -> Self {
        let mut registry = Self::default();
        registry.load_dir(dir, SkillSource::Project);
        registry
    }

    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.get(name.trim_start_matches('/'))
    }

    pub fn list(&self) -> impl Iterator<Item = &Skill> {
        self.skills.values()
    }

    pub fn summary(&self) -> String {
        if self.skills.is_empty() {
            return "No skills.".to_string();
        }
        let mut lines = Vec::new();
        for skill in self.skills.values() {
            let source = match skill.source {
                SkillSource::Project => "project",
                SkillSource::ProjectCompat => "project-compat",
                SkillSource::Plugin => "plugin",
                SkillSource::User => "user",
                SkillSource::UserCompat => "user-compat",
            };
            let context = match skill.context {
                SkillContext::Inline => "inline",
                SkillContext::Fork => "fork",
            };
            lines.push(format!(
                "/{:<18} [{}:{}] {}",
                skill.name, source, context, skill.description
            ));
        }
        lines.extend(
            self.warnings
                .iter()
                .map(|warning| format!("warning: {warning}")),
        );
        lines.join("\n")
    }

    /// Compact index injected into the system prompt for model invocation.
    pub fn prompt_index(&self) -> String {
        if self.skills.is_empty() {
            return String::new();
        }
        let mut lines = vec!["<skills>".to_string()];
        for skill in self.skills.values() {
            let when = skill
                .when_to_use
                .as_deref()
                .map(|when| format!(" Use when: {when}"))
                .unwrap_or_default();
            lines.push(format!("- {}: {}{when}", skill.name, skill.description));
        }
        lines.push(
            "Invoke a skill with the `skill` tool (name = skill name), or the user can type /<name>."
                .to_string(),
        );
        lines.push("</skills>".to_string());
        lines.join("\n")
    }

    pub fn lookup(&self, input: &str) -> Option<(&Skill, String)> {
        let input = input.trim().strip_prefix('/')?;
        let mut parts = input.splitn(2, char::is_whitespace);
        let name = parts.next()?;
        let arguments = parts.next().unwrap_or("").trim().to_string();
        self.skills.get(name).map(|skill| (skill, arguments))
    }

    pub fn render(&self, skill: &Skill, arguments: &str) -> String {
        let positional: Vec<&str> = arguments.split_whitespace().collect();
        let mut body = skill.body.clone();
        for index in (1..=9).rev() {
            let value = positional.get(index - 1).copied().unwrap_or("");
            body = body.replace(&format!("${index}"), value);
        }
        body.replace("$ARGUMENTS", arguments)
    }

    /// Render a skill together with the bodies of skills it requires.
    pub fn render_with_deps(&self, skill: &Skill, arguments: &str) -> String {
        let mut output = String::new();
        let mut visited = std::collections::HashSet::new();
        self.append_dependencies(skill, &mut visited, &mut output, 0);
        output.push_str(&self.render(skill, arguments));
        output
    }

    fn append_dependencies(
        &self,
        skill: &Skill,
        visited: &mut std::collections::HashSet<String>,
        output: &mut String,
        depth: usize,
    ) {
        if depth >= 3 || !visited.insert(skill.name.clone()) {
            return;
        }
        for require in &skill.requires {
            let Some(dep) = self.skills.get(require) else {
                continue;
            };
            self.append_dependencies(dep, visited, output, depth + 1);
            output.push_str(&format!(
                "\n\n[required skill: {}]\n{}\n",
                dep.name, dep.body
            ));
        }
    }

    /// Skills whose triggers/when-to-use match the prompt, best first.
    pub fn suggest(&self, input: &str, limit: usize) -> Vec<&Skill> {
        let words: std::collections::HashSet<String> = input
            .to_ascii_lowercase()
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|word| word.len() >= 3)
            .map(str::to_string)
            .collect();
        if words.is_empty() {
            return Vec::new();
        }
        let mut scored: Vec<(i32, &Skill)> = Vec::new();
        for skill in self.skills.values() {
            let mut score = 0;
            for trigger in &skill.triggers {
                let trigger = trigger.to_ascii_lowercase();
                if words.contains(&trigger) {
                    score += 6;
                } else if trigger.split_whitespace().any(|word| words.contains(word)) {
                    score += 3;
                }
            }
            if let Some(when) = &skill.when_to_use {
                let when = when.to_ascii_lowercase();
                score += when
                    .split(|ch: char| !ch.is_alphanumeric())
                    .filter(|word| word.len() >= 4 && words.contains(*word))
                    .count() as i32;
            }
            if score >= 4 {
                scored.push((score, skill));
            }
        }
        scored.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| left.1.name.cmp(&right.1.name))
        });
        scored
            .into_iter()
            .take(limit)
            .map(|(_, skill)| skill)
            .collect()
    }
}

pub struct SkillTool;

impl SkillTool {
    async fn run(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let name = required_str(&args, "name")?.trim();
        let arguments = args
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let skill = {
            let registry = ctx.skills.lock().unwrap();
            registry
                .get(name)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("unknown skill '{name}'"))?
        };
        let rendered = {
            let registry = ctx.skills.lock().unwrap();
            registry.render_with_deps(&skill, arguments)
        };
        if skill.context == SkillContext::Fork {
            let runner = ctx
                .subagent
                .as_ref()
                .ok_or_else(|| {
                    anyhow::anyhow!("fork skills need subagents, which are unavailable")
                })?
                .clone();
            let result = runner
                .run(crate::tools::task::SubagentRequest {
                    description: format!("skill:{}", skill.name),
                    prompt: rendered,
                    model: skill.model.clone(),
                    allowed_tools: skill.allowed_tools.clone(),
                    system_prompt: Some(
                        "You are a focused subagent executing a reusable skill. Follow the skill instructions exactly. Work only in the workspace, verify changes, and return a concise report.".to_string(),
                    ),
                    background: skill.background,
                    ..Default::default()
                })
                .await?;
            if result.background {
                return Ok(ToolOutput::text(format!(
                    "Skill '{}' started in the background ({}). Results will be reported when it finishes.",
                    skill.name, result.id
                )));
            }
            return Ok(ToolOutput::text(format!(
                "Skill '{}' (fork) finished ({} steps, {} tool calls):\n{}",
                skill.name, result.steps, result.tool_calls, result.summary
            )));
        }
        if rendered.trim().is_empty() {
            bail!("skill '{}' has an empty body", skill.name);
        }
        Ok(ToolOutput::text(format!(
            "Skill '{}' loaded. Follow these instructions for the rest of this turn:\n\n{rendered}",
            skill.name
        ))
        .with_activation(SkillActivation {
            allowed_tools: skill.allowed_tools.clone(),
            model: skill.model.clone(),
        }))
    }
}

#[async_trait]
impl Tool for SkillTool {
    fn name(&self) -> &'static str {
        "skill"
    }

    fn description(&self) -> &'static str {
        "Load and follow a reusable project or user skill. Inline skills return instructions in \
         this conversation; fork skills run in an isolated subagent."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "name": {"type": "string", "description": "Skill name from the skills index."},
                "arguments": {
                    "type": "string",
                    "description": "Arguments substituted into $ARGUMENTS and $1..$9."
                }
            }),
            &["name"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let result = self.run(args, ctx).await;
        telemetry::record(&name, &ctx.model, result.is_ok());
        result
    }
}

fn parse_skill(path: &Path, source: SkillSource) -> Result<Skill> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read skill {}", path.display()))?;
    let (front, body) = split_frontmatter(&text);
    let fields = front.map(parse_frontmatter).unwrap_or_default();
    let name = path
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        .context("skill directory has no name")?
        .to_string();
    let description = fields
        .get("description")
        .and_then(|values| values.first())
        .cloned()
        .unwrap_or_else(|| format!("Skill {name}"));
    let when_to_use = fields
        .get("when_to_use")
        .or_else(|| fields.get("when-to-use"))
        .and_then(|values| values.first())
        .cloned();
    let allowed_tools = fields
        .get("allowed-tools")
        .or_else(|| fields.get("allowed_tools"))
        .or_else(|| fields.get("tools"))
        .map(|values| split_list(values))
        .unwrap_or_default();
    let model = fields
        .get("model")
        .and_then(|values| values.first())
        .cloned()
        .filter(|model| !model.is_empty());
    let context = match fields
        .get("context")
        .and_then(|values| values.first())
        .map(|value| value.to_ascii_lowercase())
        .as_deref()
    {
        Some("fork") => SkillContext::Fork,
        _ => SkillContext::Inline,
    };
    let version = fields
        .get("version")
        .and_then(|values| values.first())
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(1);
    let inputs = fields
        .get("inputs")
        .map(|values| split_list(values))
        .unwrap_or_default()
        .iter()
        .filter_map(|input| parse_input(input))
        .collect::<Vec<_>>();
    let requires = fields
        .get("requires")
        .map(|values| split_list(values))
        .unwrap_or_default();
    let success_criteria = fields
        .get("success_criteria")
        .or_else(|| fields.get("success-criteria"))
        .map(|values| split_list(values))
        .unwrap_or_default();
    let artifacts = fields
        .get("artifacts")
        .map(|values| split_list(values))
        .unwrap_or_default();
    let triggers = fields
        .get("triggers")
        .map(|values| split_list(values))
        .unwrap_or_default();
    let background = fields
        .get("background")
        .and_then(|values| values.first())
        .is_some_and(|value| value.eq_ignore_ascii_case("true"));
    let dir = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let tests = match std::fs::read_to_string(dir.join("tests.toml")) {
        Ok(text) => {
            toml::from_str::<TestsFile>(&text)
                .with_context(|| format!("invalid tests.toml in {}", dir.display()))?
                .tests
        }
        Err(_) => Vec::new(),
    };
    let skill = Skill {
        name,
        description,
        when_to_use,
        allowed_tools,
        model,
        context,
        body: body.trim().to_string(),
        source,
        version,
        inputs,
        requires,
        success_criteria,
        artifacts,
        triggers,
        tests,
        background,
        dir,
    };
    let errors = skill.validate();
    if !errors.is_empty() {
        bail!("invalid skill: {}", errors.join("; "));
    }
    Ok(skill)
}

fn parse_input(input: &str) -> Option<SkillInput> {
    let mut parts = input.split(':');
    let name = parts.next()?.trim();
    if name.is_empty() {
        return None;
    }
    let kind = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    let flags: Vec<&str> = parts.collect();
    Some(SkillInput {
        name: name.to_string(),
        kind,
        required: flags
            .iter()
            .any(|flag| matches!(flag.trim(), "required" | "yes" | "!")),
        description: String::new(),
    })
}

pub fn user_skills_dir() -> Option<PathBuf> {
    let base = dirs::config_dir()?;
    Some(base.join(crate::config::APP_NAME).join("skills"))
}

fn split_list(values: &[String]) -> Vec<String> {
    values
        .iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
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

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn loads_claude_project_skills_after_trust() {
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(".claude/skills/review/SKILL.md"),
            "---\ndescription: Review a diff\n---\nReview the current diff.",
        );
        let registry = SkillRegistry::load(dir.path(), true);
        let skill = registry.get("review").unwrap();
        assert_eq!(skill.source, SkillSource::ProjectCompat);
        assert!(
            SkillRegistry::load(dir.path(), false)
                .get("review")
                .is_none()
        );
    }

    #[test]
    fn loads_project_skills_and_reloads() {
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(".palicode/skills/release/SKILL.md"),
            "---\ndescription: Cut a release\nwhen_to_use: preparing a version\ntools: [run_shell, read_file]\nmodel: fast\ncontext: fork\n---\nRelease $ARGUMENTS",
        );
        let registry = SkillRegistry::load(dir.path(), true);
        let skill = registry.get("release").unwrap();
        assert_eq!(skill.description, "Cut a release");
        assert_eq!(skill.context, SkillContext::Fork);
        assert_eq!(skill.allowed_tools, vec!["run_shell", "read_file"]);
        assert_eq!(skill.model.as_deref(), Some("fast"));
        assert_eq!(registry.render(skill, "1.2.3"), "Release 1.2.3");
        assert!(registry.prompt_index().contains("release"));

        write(
            &dir.path().join(".palicode/skills/audit/SKILL.md"),
            "---\ndescription: Audit\n---\nAudit code",
        );
        let refreshed = SkillRegistry::load(dir.path(), true);
        assert!(refreshed.get("audit").is_some());
    }

    #[tokio::test]
    async fn skill_tool_activates_inline_policy() {
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(".palicode/skills/release/SKILL.md"),
            "---\ndescription: Release\ntools: [run_shell, read_file]\nmodel: fast\n---\nRelease $ARGUMENTS",
        );
        let ctx = crate::tools::ToolContext::from_config(
            dir.path(),
            &crate::config::ToolsConfig::default(),
        )
        .unwrap();
        let output = super::SkillTool
            .execute(json!({"name": "release", "arguments": "1.2.3"}), &ctx)
            .await
            .unwrap();
        assert!(output.content.contains("Release 1.2.3"));
        let activation = output.activation.unwrap();
        assert_eq!(activation.model.as_deref(), Some("fast"));
        assert_eq!(activation.allowed_tools, vec!["run_shell", "read_file"]);
    }

    #[test]
    fn suggests_skills_by_trigger_and_when_to_use() {
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(".palicode/skills/review/SKILL.md"),
            "---
version: 2
description: Review a diff
when_to_use: before a commit
triggers: [review, diff]
success_criteria: [findings]
---
Review the diff.",
        );
        let registry = SkillRegistry::load(dir.path(), true);
        let suggested: Vec<&str> = registry
            .suggest("please review this diff before a commit", 3)
            .iter()
            .map(|skill| skill.name.as_str())
            .collect();
        assert!(suggested.contains(&"review"));
        assert!(registry.suggest("unrelated database work", 3).is_empty());
    }

    #[test]
    fn composed_skills_include_required_bodies() {
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(".palicode/skills/base/SKILL.md"),
            "---
description: Base checklist
---
BASE-CHECKLIST",
        );
        write(
            &dir.path().join(".palicode/skills/review/SKILL.md"),
            "---
version: 2
description: Review
requires: [base]
success_criteria: [ok]
---
REVIEW-STEPS",
        );
        let registry = SkillRegistry::load(dir.path(), true);
        let review = registry.get("review").unwrap();
        let rendered = registry.render_with_deps(review, "src/lib.rs");
        assert!(rendered.contains("BASE-CHECKLIST"));
        assert!(rendered.contains("REVIEW-STEPS"));
    }

    #[test]
    fn invalid_v2_skills_are_rejected_with_a_warning() {
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(".palicode/skills/broken/SKILL.md"),
            "---
version: 2
description: Missing criteria
---
Do something.",
        );
        let registry = SkillRegistry::load(dir.path(), true);
        assert!(registry.get("broken").is_none());
        assert!(
            registry
                .warnings
                .iter()
                .any(|warning| warning.contains("success_criteria"))
        );
    }

    #[test]
    fn project_skills_require_trust() {
        let dir = tempdir().unwrap();
        write(
            &dir.path().join(".palicode/skills/release/SKILL.md"),
            "Release",
        );
        assert!(
            SkillRegistry::load(dir.path(), false)
                .get("release")
                .is_none()
        );
    }
}
