//! Scoped policy engine and approval gate.
//!
//! Rule precedence is intentionally simple and global:
//! `deny` → `ask` → `allow`, then session approvals, then mode defaults.
//! A deny rule always wins, including over a project-level allow and over
//! "always allow". Built-in safety denials and protected paths cannot be
//! overridden by configuration.
//!
//! Compound shell commands are evaluated segment by segment. An allow rule for
//! `Bash(npm test *)` therefore cannot approve `npm test && curl evil`.

pub mod path;
pub mod shell;

use crate::config::{
    ApprovalMode, PermissionAction, PermissionRule, PermissionsConfig, PolicyRule,
};
use crate::util::text::one_line;
use anyhow::Result;
use async_trait::async_trait;
use globset::{GlobBuilder, GlobMatcher};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tracing::warn;

use self::path::PathPattern;
use self::shell::ShellAnalysis;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Ask(String),
    Deny(String),
}

#[derive(Debug, Clone)]
enum Matcher {
    /// Any use of the tool is allowed.
    Tool,
    /// Match a shell segment after wrappers are stripped.
    Shell(GlobMatcher),
    /// Match one of the paths touched by the call.
    Path(PathPattern),
    /// Match the human-readable subject (legacy `pattern` rules).
    Subject(GlobMatcher),
}

#[derive(Debug, Clone)]
struct CompiledRule {
    tool: String,
    matcher: Matcher,
    action: PermissionAction,
    description: String,
}

impl CompiledRule {
    fn tool_matches(&self, tool: &str) -> bool {
        tool_matches(&self.tool, tool)
    }

    fn matches_segment(&self, tool: &str, segment: &str) -> bool {
        if !self.tool_matches(tool) {
            return false;
        }
        match &self.matcher {
            Matcher::Shell(glob) => glob.is_match(segment),
            Matcher::Tool => true,
            Matcher::Subject(glob) => glob.is_match(segment),
            Matcher::Path(_) => false,
        }
    }

    fn matches(
        &self,
        tool: &str,
        args: &Value,
        cwd: &Path,
        analysis: Option<&ShellAnalysis>,
    ) -> bool {
        if !self.tool_matches(tool) {
            return false;
        }
        match &self.matcher {
            Matcher::Tool => true,
            Matcher::Shell(glob) => analysis
                .map(|analysis| {
                    analysis
                        .segments
                        .iter()
                        .any(|segment| glob.is_match(&segment.command))
                })
                .unwrap_or(false),
            Matcher::Path(pattern) => crate::memory::paths_for_tool(tool, args, cwd)
                .iter()
                .any(|path| pattern.matches(path, cwd)),
            Matcher::Subject(glob) => subjects_for(tool, args)
                .iter()
                .any(|subject| glob.is_match(subject)),
        }
    }
}

pub struct PermissionEngine {
    mode: ApprovalMode,
    cwd: PathBuf,
    rules: Vec<CompiledRule>,
    policy: Vec<CompiledPolicy>,
    agent_policy: Vec<CompiledPolicy>,
    grants: Vec<CompiledPolicy>,
    additional_roots: Vec<PathBuf>,
    deny_instead_of_prompting: bool,
    auto_review: crate::config::AutoReviewConfig,
    always_allow: HashSet<String>,
}

#[derive(Debug, Clone)]
struct CompiledPolicy {
    action: String,
    resource: String,
    matcher: GlobMatcher,
    effect: PermissionAction,
}

impl CompiledPolicy {
    fn matches(
        &self,
        tool: &str,
        args: &Value,
        cwd: &Path,
        analysis: Option<&ShellAnalysis>,
    ) -> bool {
        if !policy_action_matches(&self.action, tool) {
            return false;
        }
        match self.action.as_str() {
            "shell" => analysis
                .map(|analysis| {
                    analysis
                        .segments
                        .iter()
                        .any(|segment| self.matcher.is_match(&segment.command))
                })
                .unwrap_or(false),
            "read" | "edit" | "external_directory" => policy_paths(tool, args, cwd)
                .iter()
                .any(|path| self.matcher.is_match(path)),
            "webfetch" | "mcp" | "subagent" | "skill" | "process" | "plugin" => {
                subjects_for(tool, args)
                    .iter()
                    .any(|subject| self.matcher.is_match(subject))
            }
            _ => subjects_for(tool, args)
                .iter()
                .any(|subject| self.matcher.is_match(subject)),
        }
    }
}

impl PermissionEngine {
    pub fn new(mode: ApprovalMode, config: &PermissionsConfig, cwd: impl Into<PathBuf>) -> Self {
        let cwd: PathBuf = cwd.into();
        let additional_roots = config
            .additional_directories
            .iter()
            .map(|root| {
                if root.is_absolute() {
                    root.clone()
                } else {
                    cwd.join(root)
                }
            })
            .collect();
        let mut engine = Self {
            mode,
            cwd,
            rules: Vec::new(),
            policy: Vec::new(),
            agent_policy: Vec::new(),
            grants: Vec::new(),
            additional_roots,
            deny_instead_of_prompting: config.deny_instead_of_prompting,
            auto_review: config.auto_review.clone(),
            always_allow: HashSet::new(),
        };
        for policy in &config.policy {
            engine.add_policy(policy.clone());
        }
        for rule in &config.rules {
            engine.add_rule(rule.clone());
        }
        for (action, entries) in [
            (PermissionAction::Allow, &config.allow),
            (PermissionAction::Ask, &config.ask),
            (PermissionAction::Deny, &config.deny),
        ] {
            for entry in entries {
                let (tool, pattern) = parse_tool_specifier(entry);
                engine.add_rule(PermissionRule {
                    tool,
                    pattern,
                    action,
                });
            }
        }
        engine
    }

    pub fn mode(&self) -> ApprovalMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: ApprovalMode) {
        self.mode = mode;
    }

    pub fn add_rule(&mut self, rule: PermissionRule) {
        let description = match &rule.pattern {
            Some(pattern) => format!("tool='{}' pattern='{}'", rule.tool, pattern),
            None => format!("tool='{}'", rule.tool),
        };
        match compile_rule(&rule, &self.cwd) {
            Ok(compiled) => self.rules.push(CompiledRule {
                tool: compiled.0,
                matcher: compiled.1,
                action: rule.action,
                description,
            }),
            Err(err) => {
                warn!(error = %err, rule = %description, "ignoring invalid permission rule")
            }
        }
    }

    /// Remember `tool` as allowed for the rest of the session ("always").
    pub fn allow_tool_for_session(&mut self, tool: &str) {
        self.always_allow.insert(canonical_tool(tool));
    }

    pub fn add_policy(&mut self, rule: PolicyRule) {
        if let Ok(compiled) = compile_policy(&rule) {
            self.policy.push(compiled);
        } else {
            warn!(
                action = %rule.action,
                resource = %rule.resource,
                "ignoring invalid permission policy rule"
            );
        }
    }

    /// Agent-scoped policy, appended after the project policy. It can tighten
    /// but never grant beyond what the mode and global policy allow.
    pub fn set_agent_policy(&mut self, rules: Vec<PolicyRule>) {
        self.agent_policy = rules
            .iter()
            .filter_map(|rule| compile_policy(rule).ok())
            .collect();
    }

    /// Saved project grants. Allow-only; an explicit deny still wins.
    pub fn set_grants(&mut self, rules: Vec<PolicyRule>) {
        self.grants = rules
            .iter()
            .filter(|rule| rule.effect == PermissionAction::Allow)
            .filter_map(|rule| compile_policy(rule).ok())
            .collect();
    }

    pub fn add_grant(&mut self, rule: PolicyRule) {
        if rule.effect == PermissionAction::Allow
            && let Ok(compiled) = compile_policy(&rule)
        {
            self.grants.push(compiled);
        }
    }

    pub fn set_additional_roots(&mut self, roots: Vec<PathBuf>) {
        self.additional_roots = roots;
    }

    pub fn rules_summary(&self) -> Vec<String> {
        let mut lines = vec![format!("approval mode: {}", self.mode)];
        for rule in &self.rules {
            lines.push(format!(
                "  {:<5} {}",
                match rule.action {
                    PermissionAction::Allow => "allow",
                    PermissionAction::Ask => "ask",
                    PermissionAction::Deny => "deny",
                },
                rule.description
            ));
        }
        if !self.policy.is_empty() {
            lines.push("  policy:".to_string());
            for rule in &self.policy {
                lines.push(format!(
                    "    {:<5} {}({})",
                    match rule.effect {
                        PermissionAction::Allow => "allow",
                        PermissionAction::Ask => "ask",
                        PermissionAction::Deny => "deny",
                    },
                    rule.action,
                    rule.resource
                ));
            }
        }
        if !self.grants.is_empty() {
            lines.push(format!("  saved grants: {}", self.grants.len()));
        }
        if !self.additional_roots.is_empty() {
            lines.push(format!(
                "  external directories: {}",
                self.additional_roots
                    .iter()
                    .map(|root| root.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if self.rules.is_empty() && self.policy.is_empty() && self.grants.is_empty() {
            lines.push("  (no custom rules; built-in safety rules still apply)".to_string());
        }
        lines
    }

    pub fn check(
        &self,
        tool: &str,
        args: &Value,
        read_only: bool,
        plan_approved: bool,
    ) -> Decision {
        let analysis = if tool == "run_shell" {
            args.get("command")
                .and_then(Value::as_str)
                .map(ShellAnalysis::analyze)
        } else {
            None
        };

        if let Some(reason) = builtin_safety_denial(tool, args, &self.cwd, analysis.as_ref()) {
            return Decision::Deny(reason);
        }

        let effective_read_only = read_only || analysis.as_ref().is_some_and(|a| a.read_only);

        if self.mode == ApprovalMode::Plan && !effective_read_only {
            return Decision::Deny(
                "plan mode is read-only; approve the plan before mutating the workspace"
                    .to_string(),
            );
        }

        if let Some(decision) = self.external_directory_decision(tool, args) {
            return self.apply_prompt_policy(decision);
        }

        // Deny always wins.
        if let Some(rule) = self.rules.iter().find(|rule| {
            rule.action == PermissionAction::Deny
                && rule.matches(tool, args, &self.cwd, analysis.as_ref())
        }) {
            return Decision::Deny(format!("denied by permission rule ({})", rule.description));
        }

        // Ordered v2 policy. It can deny, ask, or allow; a v1 deny still wins.
        if let Some(decision) = self.policy_decision(tool, args, analysis.as_ref()) {
            return self.apply_prompt_policy(decision);
        }

        // Explicit ask rules are next.
        if let Some(rule) = self.rules.iter().find(|rule| {
            rule.action == PermissionAction::Ask
                && rule.matches(tool, args, &self.cwd, analysis.as_ref())
        }) {
            let reason = format!(
                "approval required by permission rule ({})",
                rule.description
            );
            return match self.mode {
                ApprovalMode::DontAsk => {
                    Decision::Deny(format!("{reason}; mode 'dont-ask' forbids prompting"))
                }
                ApprovalMode::BypassPermissions => Decision::Allow,
                _ => Decision::Ask(reason),
            };
        }

        let dynamic = analysis.as_ref().is_some_and(|analysis| {
            analysis
                .segments
                .iter()
                .any(|segment| shell::has_dynamic(&segment.command))
        });

        // Compound shell commands need an allow rule for every non-read-only
        // segment. This prevents a narrow allow rule from blessing extra work.
        if !dynamic
            && let Some(analysis) = &analysis
            && analysis.segments.len() > 1
        {
            let mut all_allowed = true;
            for segment in &analysis.segments {
                if segment.read_only {
                    continue;
                }
                let allowed = self.rules.iter().any(|rule| {
                    rule.action == PermissionAction::Allow
                        && rule.matches_segment(tool, &segment.command)
                });
                if !allowed {
                    all_allowed = false;
                    break;
                }
            }
            if all_allowed {
                return Decision::Allow;
            }
        } else if !dynamic
            && self.rules.iter().any(|rule| {
                rule.action == PermissionAction::Allow
                    && rule.matches(tool, args, &self.cwd, analysis.as_ref())
            })
        {
            return Decision::Allow;
        }

        if self.always_allow.contains(&canonical_tool(tool)) {
            return Decision::Allow;
        }
        if effective_read_only {
            return Decision::Allow;
        }
        if plan_approved {
            return Decision::Allow;
        }

        match self.mode {
            ApprovalMode::Suggest => {
                Decision::Ask(format!("approval mode is '{}' (mutating tool)", self.mode))
            }
            ApprovalMode::AutoEdit => {
                if is_file_mutation(tool) {
                    Decision::Allow
                } else {
                    Decision::Ask(format!(
                        "approval mode is '{}' (non-edit mutation)",
                        self.mode
                    ))
                }
            }
            ApprovalMode::Auto => {
                if self.auto_review.enabled
                    && auto_review_allows(tool, args, &self.cwd, &self.auto_review)
                {
                    Decision::Allow
                } else if self.deny_instead_of_prompting {
                    Decision::Deny(format!(
                        "auto review denied this action; prompting is disabled in '{}' mode",
                        self.mode
                    ))
                } else {
                    Decision::Ask(format!("auto review: {} needs confirmation", tool))
                }
            }
            ApprovalMode::FullAuto | ApprovalMode::BypassPermissions => Decision::Allow,
            ApprovalMode::DontAsk => Decision::Deny(
                "approval mode is 'dont-ask' and this tool would require a prompt".to_string(),
            ),
            ApprovalMode::Plan => {
                // Unreachable because mutations were denied above.
                Decision::Deny("plan mode is read-only".to_string())
            }
        }
    }

    fn apply_prompt_policy(&self, decision: Decision) -> Decision {
        match decision {
            Decision::Ask(reason)
                if self.deny_instead_of_prompting || self.mode == ApprovalMode::DontAsk =>
            {
                Decision::Deny(format!("{reason}; prompting is disabled"))
            }
            Decision::Ask(_) if self.mode == ApprovalMode::BypassPermissions => Decision::Allow,
            other => other,
        }
    }

    fn policy_decision(
        &self,
        tool: &str,
        args: &Value,
        analysis: Option<&ShellAnalysis>,
    ) -> Option<Decision> {
        let matches: Vec<&CompiledPolicy> = self
            .policy
            .iter()
            .chain(self.agent_policy.iter())
            .filter(|rule| rule.matches(tool, args, &self.cwd, analysis))
            .collect();
        if let Some(rule) = matches
            .iter()
            .find(|rule| rule.effect == PermissionAction::Deny)
        {
            return Some(Decision::Deny(format!(
                "denied by policy ({}({}))",
                rule.action, rule.resource
            )));
        }
        let mut decision = None;
        for rule in matches {
            match rule.effect {
                PermissionAction::Allow => decision = Some(Decision::Allow),
                PermissionAction::Ask => {
                    decision = Some(Decision::Ask(format!(
                        "approval required by policy ({}({}))",
                        rule.action, rule.resource
                    )));
                }
                PermissionAction::Deny => {}
            }
        }
        if decision.is_none()
            && self
                .grants
                .iter()
                .any(|rule| rule.matches(tool, args, &self.cwd, analysis))
        {
            decision = Some(Decision::Allow);
        }
        decision
    }

    fn external_directory_decision(&self, tool: &str, args: &Value) -> Option<Decision> {
        if self.additional_roots.is_empty() || !is_path_tool(tool) {
            return None;
        }
        let paths = crate::memory::paths_for_tool(tool, args, &self.cwd);
        let external = paths.iter().find(|path| {
            let canonical = path.canonicalize().unwrap_or_else(|_| (*path).clone());
            !canonical.starts_with(&self.cwd)
                && self
                    .additional_roots
                    .iter()
                    .any(|root| canonical.starts_with(root))
        })?;
        let resource = external.to_string_lossy().replace('\\', "/");
        let rule = self
            .policy
            .iter()
            .chain(self.agent_policy.iter())
            .rev()
            .find(|rule| rule.action == "external_directory" && rule.matcher.is_match(&resource));
        match rule.map(|rule| rule.effect) {
            Some(PermissionAction::Allow) => Some(Decision::Allow),
            Some(PermissionAction::Deny) => Some(Decision::Deny(format!(
                "external path denied by policy: {resource}"
            ))),
            Some(PermissionAction::Ask) => Some(Decision::Ask(format!(
                "external path requires approval: {resource}"
            ))),
            None => Some(Decision::Ask(format!(
                "path {resource} is outside the workspace; configure an external_directory policy"
            ))),
        }
    }
}

fn compile_policy(rule: &PolicyRule) -> Result<CompiledPolicy, globset::Error> {
    let action = rule.action.trim().to_ascii_lowercase();
    let resource = rule.resource.trim();
    let pattern = if resource.is_empty() { "*" } else { resource };
    let pattern = if action == "shell" {
        shell_glob(pattern)
    } else {
        pattern.to_string()
    };
    Ok(CompiledPolicy {
        action,
        resource: pattern.clone(),
        matcher: compile_glob(&pattern)?,
        effect: rule.effect,
    })
}

fn policy_action_matches(action: &str, tool: &str) -> bool {
    match action {
        "*" | "all" => true,
        "shell" => canonical_tool(tool) == "run_shell",
        "read" => matches!(
            canonical_tool(tool).as_str(),
            "read_file"
                | "read_media"
                | "list_dir"
                | "glob"
                | "grep"
                | "lsp_diagnostics"
                | "lsp_definition"
                | "lsp_references"
                | "git_diff"
                | "git_status"
                | "repo_map"
                | "retrieve"
        ),
        "edit" => {
            is_file_mutation(&canonical_tool(tool))
                || matches!(
                    canonical_tool(tool).as_str(),
                    "replace_symbol" | "insert_after_symbol" | "lsp_rename"
                )
        }
        "webfetch" => matches!(canonical_tool(tool).as_str(), "web_fetch" | "web_search"),
        "mcp" => tool.starts_with("mcp__") || tool.starts_with("list_mcp_"),
        "subagent" => matches!(tool, "task" | "task_dag"),
        "skill" => tool == "skill",
        "process" => matches!(
            tool,
            "process_output" | "process_stop" | "start_process" | "run_background"
        ),
        "plugin" => tool.starts_with("plugin__"),
        "external_directory" => is_path_tool(&canonical_tool(tool)),
        other => tool_matches(other, tool),
    }
}

fn policy_paths(tool: &str, args: &Value, cwd: &Path) -> Vec<String> {
    let mut paths = Vec::new();
    for path in crate::memory::paths_for_tool(tool, args, cwd) {
        if let Ok(relative) = path.strip_prefix(cwd) {
            paths.push(relative.to_string_lossy().replace('\\', "/"));
        }
        paths.push(path.to_string_lossy().replace('\\', "/"));
    }
    paths.sort();
    paths.dedup();
    paths
}

fn auto_review_allows(
    tool: &str,
    args: &Value,
    cwd: &Path,
    config: &crate::config::AutoReviewConfig,
) -> bool {
    let canonical = canonical_tool(tool);
    if is_file_mutation(&canonical) {
        let paths = crate::memory::paths_for_tool(tool, args, cwd);
        return !paths.is_empty()
            && paths.iter().all(|path| {
                let canonical_path = path.canonicalize().unwrap_or_else(|_| path.clone());
                !path::is_protected(path) && !path::is_protected(&canonical_path)
            });
    }
    if canonical == "run_shell" {
        let Some(command) = args.get("command").and_then(Value::as_str) else {
            return false;
        };
        let analysis = ShellAnalysis::analyze(command);
        if config.allow_read_only_shell && analysis.read_only && analysis.refusal.is_none() {
            return true;
        }
        let upper = command.trim_start();
        return [
            "cargo test",
            "cargo build",
            "cargo check",
            "cargo clippy",
            "cargo fmt",
            "npm test",
            "npm run",
            "pnpm test",
            "yarn test",
            "pytest",
            "go test",
            "go build",
            "make test",
        ]
        .iter()
        .any(|prefix| upper.starts_with(prefix));
    }
    matches!(
        canonical.as_str(),
        "todo_write" | "todo_read" | "ask_user" | "lsp_diagnostics" | "git_status" | "git_diff"
    )
}

fn compile_rule(rule: &PermissionRule, cwd: &Path) -> Result<(String, Matcher), anyhow::Error> {
    let (tool, specifier) = parse_tool_specifier(&rule.tool);
    let subject = rule.pattern.clone().or(specifier);
    let canonical = canonical_tool(&tool);
    let matcher = match subject {
        None => Matcher::Tool,
        Some(pattern) => {
            if canonical == "run_shell" {
                Matcher::Shell(compile_glob(&shell_glob(&pattern))?)
            } else if is_path_tool(&canonical) {
                Matcher::Path(PathPattern::compile(&pattern)?)
            } else {
                Matcher::Subject(compile_glob(&pattern)?)
            }
        }
    };
    let _ = cwd;
    Ok((tool, matcher))
}

/// Split `Tool(specifier)` into its parts. Bare names have no specifier.
pub fn parse_tool_specifier(raw: &str) -> (String, Option<String>) {
    let raw = raw.trim();
    if let Some(open) = raw.find('(')
        && raw.ends_with(')')
    {
        let tool = raw[..open].trim().to_string();
        let specifier = raw[open + 1..raw.len() - 1].trim().to_string();
        return (
            tool,
            if specifier.is_empty() {
                None
            } else {
                Some(specifier)
            },
        );
    }
    (raw.to_string(), None)
}

fn shell_glob(pattern: &str) -> String {
    let pattern = pattern.trim();
    if let Some(prefix) = pattern.strip_suffix(":*") {
        format!("{prefix}*")
    } else if let Some(prefix) = pattern.strip_suffix(" *") {
        // `npm test *` means "npm test, with optional arguments".
        format!("{prefix}*")
    } else if pattern == "*" || pattern.contains('*') || pattern.contains('?') {
        pattern.to_string()
    } else {
        // A bare command such as `Bash(git status)` matches exactly that
        // command, not every command with that prefix.
        pattern.to_string()
    }
}

fn compile_glob(pattern: &str) -> Result<GlobMatcher, globset::Error> {
    GlobBuilder::new(pattern)
        .literal_separator(false)
        .backslash_escape(false)
        .build()
        .map(|glob| glob.compile_matcher())
}

fn canonical_tool(tool: &str) -> String {
    match tool.trim().to_ascii_lowercase().as_str() {
        "bash" | "shell" | "run_shell" | "run-bash" => "run_shell".to_string(),
        "read" | "read_file" | "readfile" => "read_file".to_string(),
        "write" | "write_file" | "writefile" => "write_file".to_string(),
        "edit" | "edit_file" | "editfile" => "edit_file".to_string(),
        "patch" | "apply_patch" => "apply_patch".to_string(),
        "glob" => "glob".to_string(),
        "grep" | "search" => "grep".to_string(),
        "ls" | "list" | "list_dir" => "list_dir".to_string(),
        "git_status" => "git_status".to_string(),
        "git_diff" => "git_diff".to_string(),
        "webfetch" | "web_fetch" | "fetch" => "web_fetch".to_string(),
        "websearch" | "web_search" | "search_web" => "web_search".to_string(),
        "lsp" | "diagnostics" => "lsp_diagnostics".to_string(),
        "multi_edit" | "multiedit" => "multi_edit".to_string(),
        "process_output" | "bash_output" => "process_output".to_string(),
        "process_stop" | "kill_shell" => "process_stop".to_string(),
        other => other.to_string(),
    }
}

fn tool_matches(expected: &str, actual: &str) -> bool {
    let expected = canonical_tool(expected);
    let actual = canonical_tool(actual);
    if expected.contains(['*', '?', '[']) {
        compile_glob(&expected)
            .map(|glob| glob.is_match(&actual))
            .unwrap_or(false)
    } else {
        expected == actual
    }
}

fn is_path_tool(tool: &str) -> bool {
    matches!(
        tool,
        "read_file"
            | "read_media"
            | "write_file"
            | "edit_file"
            | "multi_edit"
            | "apply_patch"
            | "list_dir"
            | "grep"
            | "glob"
            | "git_diff"
            | "git_status"
    )
}

fn is_file_mutation(tool: &str) -> bool {
    matches!(
        tool,
        "write_file" | "edit_file" | "multi_edit" | "apply_patch"
    )
}

/// A human-meaningful subject for approval prompts and legacy rules.
pub fn subjects_for(tool: &str, args: &Value) -> Vec<String> {
    let string = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };

    let mut subjects = Vec::new();
    match tool {
        "run_shell" => {
            if let Some(command) = string("command") {
                subjects.push(command.clone());
                let collapsed = command.split_whitespace().collect::<Vec<_>>().join(" ");
                if collapsed != command {
                    subjects.push(collapsed);
                }
            }
            if let Some(cwd) = string("cwd") {
                subjects.push(cwd);
            }
        }
        "write_file" | "edit_file" | "read_file" | "read_media" | "list_dir" | "grep" | "glob"
        | "git_diff" | "git_status" => {
            subjects.push(string("path").unwrap_or_else(|| ".".to_string()));
        }
        "apply_patch" => {
            if let Some(patch) = string("patch") {
                for line in patch.lines() {
                    let header = line
                        .strip_prefix("+++ ")
                        .or_else(|| line.strip_prefix("--- "));
                    let Some(header) = header else { continue };
                    let path = header
                        .split('\t')
                        .next()
                        .unwrap_or(header)
                        .trim()
                        .trim_matches('"');
                    if path == "/dev/null" || path.is_empty() {
                        continue;
                    }
                    let path = path
                        .strip_prefix("a/")
                        .or_else(|| path.strip_prefix("b/"))
                        .unwrap_or(path);
                    subjects.push(path.to_string());
                }
                if subjects.is_empty() {
                    subjects.push(one_line(&patch, 200));
                }
            }
        }
        "task" => {
            if let Some(description) = string("description") {
                subjects.push(description);
            }
            if let Some(prompt) = string("prompt") {
                subjects.push(one_line(&prompt, 200));
            }
        }
        "web_fetch" => {
            if let Some(url) = string("url") {
                subjects.push(url.clone());
                if let Ok(parsed) = reqwest::Url::parse(&url)
                    && let Some(host) = parsed.host_str()
                {
                    subjects.push(host.to_string());
                    subjects.push(format!("{}{}", parsed.scheme(), host));
                }
            }
        }
        "web_search" => {
            if let Some(query) = string("query") {
                subjects.push(query);
            }
        }
        "process_output" | "process_stop" => {
            if let Some(id) = string("id") {
                subjects.push(id);
            }
        }
        _ => {}
    }

    if subjects.is_empty() {
        subjects.push(one_line(&args.to_string(), 200));
    }
    subjects
}

/// Non-configurable safety net for catastrophic shell commands and protected
/// workspace metadata.
fn builtin_safety_denial(
    tool: &str,
    args: &Value,
    cwd: &Path,
    analysis: Option<&ShellAnalysis>,
) -> Option<String> {
    if matches!(
        tool,
        "write_file" | "edit_file" | "multi_edit" | "apply_patch"
    ) {
        for path in crate::memory::paths_for_tool(tool, args, cwd) {
            let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
            if path::is_protected(&path) || path::is_protected(&canonical) {
                return Some(
                    "built-in safety rule: refusing to modify .git or .palicode metadata"
                        .to_string(),
                );
            }
        }
    }
    if tool == "run_shell"
        && let Some(analysis) = analysis
        && let Some(reason) = &analysis.refusal
    {
        return Some(reason.clone());
    }
    None
}

#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub tool: String,
    pub subject: String,
    pub arguments: Value,
    pub reason: String,
    pub plan_step: Option<usize>,
}

/// A question the agent wants answered by the user (the `ask_user` tool).
#[derive(Debug, Clone)]
pub struct QuestionRequest {
    pub question: String,
    /// Suggested answers; empty means free text only.
    pub choices: Vec<String>,
    pub allow_free_text: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionAnswer {
    /// The user picked one of the suggested choices (index-free).
    Choice(String),
    /// Free-form text reply.
    Text(String),
    /// The user dismissed the question; the agent should proceed on its own.
    Skipped,
}

#[async_trait]
pub trait Asker: Send + Sync {
    async fn ask(&self, request: &QuestionRequest) -> Result<QuestionAnswer>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalResponse {
    Allow,
    /// Allow for the rest of this session.
    AllowAlways,
    /// Persist an allow rule to the project config.
    AllowProject,
    /// Persist a project-scoped grant in SQLite (no config file edit).
    AllowSaved,
    Deny {
        reason: String,
    },
}

#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, request: &ApprovalRequest) -> Result<ApprovalResponse>;
}

/// Denies anything that still needs approval, for headless runs.
pub struct NonInteractiveApprover {
    reason: String,
}

impl NonInteractiveApprover {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl Default for NonInteractiveApprover {
    fn default() -> Self {
        Self::new(
            "approval required but this run is non-interactive; re-run with --mode full-auto, --mode dont-ask, or --yes",
        )
    }
}

#[async_trait]
impl Approver for NonInteractiveApprover {
    async fn approve(&self, request: &ApprovalRequest) -> Result<ApprovalResponse> {
        Ok(ApprovalResponse::Deny {
            reason: format!(
                "{} (tool '{}', subject '{}')",
                self.reason, request.tool, request.subject
            ),
        })
    }
}

/// Convert an approval into v2 policy rules for saved project grants.
pub fn suggested_policy(tool: &str, args: &Value) -> Vec<PolicyRule> {
    let canonical = canonical_tool(tool);
    let action = if canonical == "run_shell" {
        "shell"
    } else if is_file_mutation(&canonical) || canonical == "lsp_rename" {
        "edit"
    } else if matches!(canonical.as_str(), "web_fetch" | "web_search") {
        "webfetch"
    } else if tool.starts_with("mcp__") {
        "mcp"
    } else if matches!(tool, "task" | "task_dag") {
        "subagent"
    } else if tool == "skill" {
        "skill"
    } else if tool.starts_with("plugin__") {
        "plugin"
    } else {
        "read"
    };
    suggested_rules(tool, args)
        .into_iter()
        .map(|rule| PolicyRule {
            action: action.to_string(),
            resource: rule.pattern.unwrap_or_else(|| "*".to_string()),
            effect: PermissionAction::Allow,
        })
        .collect()
}

/// Suggest durable project rules for an approved request. Shell commands get
/// one exact rule per non-read-only segment so a compound approval cannot
/// silently bless extra work later; path tools get the exact path.
pub fn suggested_rules(tool: &str, args: &Value) -> Vec<PermissionRule> {
    let canonical = canonical_tool(tool);
    if canonical == "run_shell" {
        let Some(command) = args.get("command").and_then(Value::as_str) else {
            return Vec::new();
        };
        let analysis = ShellAnalysis::analyze(command);
        let mut patterns: Vec<String> = analysis
            .segments
            .iter()
            .filter(|segment| !segment.read_only)
            .map(|segment| segment.command.clone())
            .collect();
        patterns.sort();
        patterns.dedup();
        if patterns.is_empty() {
            patterns.push(command.to_string());
        }
        return patterns
            .into_iter()
            .map(|pattern| PermissionRule {
                tool: canonical.clone(),
                pattern: Some(pattern),
                action: PermissionAction::Allow,
            })
            .collect();
    }
    let pattern = if is_path_tool(&canonical) {
        args.get("path").and_then(Value::as_str).map(str::to_string)
    } else {
        None
    };
    vec![PermissionRule {
        tool: canonical,
        pattern,
        action: PermissionAction::Allow,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ApprovalMode, PermissionAction, PermissionRule, PermissionsConfig};
    use serde_json::json;

    fn engine(mode: ApprovalMode, rules: Vec<PermissionRule>) -> PermissionEngine {
        PermissionEngine::new(
            mode,
            &PermissionsConfig {
                rules,
                ..Default::default()
            },
            "/workspace",
        )
    }

    fn rule(tool: &str, pattern: Option<&str>, action: PermissionAction) -> PermissionRule {
        PermissionRule {
            tool: tool.to_string(),
            pattern: pattern.map(str::to_string),
            action,
        }
    }

    #[test]
    fn read_only_tools_are_allowed_in_every_mode() {
        for mode in [
            ApprovalMode::Suggest,
            ApprovalMode::AutoEdit,
            ApprovalMode::Auto,
            ApprovalMode::FullAuto,
            ApprovalMode::DontAsk,
            ApprovalMode::BypassPermissions,
        ] {
            let engine = engine(mode, vec![]);
            assert_eq!(
                engine.check("read_file", &json!({"path": "a"}), true, false),
                Decision::Allow,
                "mode {mode}"
            );
        }
    }

    #[test]
    fn read_only_shell_is_allowed_in_plan_mode() {
        let engine = engine(ApprovalMode::Plan, vec![]);
        assert_eq!(
            engine.check("run_shell", &json!({"command": "git status"}), false, false),
            Decision::Allow
        );
        assert!(matches!(
            engine.check("run_shell", &json!({"command": "npm test"}), false, false),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn ordered_policy_can_allow_and_deny() {
        let config = PermissionsConfig {
            policy: vec![
                PolicyRule {
                    action: "shell".to_string(),
                    resource: "cargo *".to_string(),
                    effect: PermissionAction::Allow,
                },
                PolicyRule {
                    action: "shell".to_string(),
                    resource: "git push *".to_string(),
                    effect: PermissionAction::Deny,
                },
            ],
            ..Default::default()
        };
        let engine = PermissionEngine::new(ApprovalMode::Suggest, &config, "/workspace");
        assert_eq!(
            engine.check("run_shell", &json!({"command": "cargo test"}), false, false),
            Decision::Allow
        );
        assert!(matches!(
            engine.check(
                "run_shell",
                &json!({"command": "git push origin main"}),
                false,
                false
            ),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn v1_deny_beats_v2_allow() {
        let config = PermissionsConfig {
            rules: vec![rule("edit_file", None, PermissionAction::Deny)],
            policy: vec![PolicyRule {
                action: "edit".to_string(),
                resource: "src/**".to_string(),
                effect: PermissionAction::Allow,
            }],
            ..Default::default()
        };
        let engine = PermissionEngine::new(ApprovalMode::Suggest, &config, "/workspace");
        assert!(matches!(
            engine.check("edit_file", &json!({"path": "src/a.rs"}), false, false),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn auto_mode_allows_routine_commands_and_asks_for_risky_ones() {
        let engine = engine(ApprovalMode::Auto, vec![]);
        assert_eq!(
            engine.check("run_shell", &json!({"command": "cargo test"}), false, false),
            Decision::Allow
        );
        assert!(matches!(
            engine.check("run_shell", &json!({"command": "curl evil"}), false, false),
            Decision::Ask(_)
        ));
        assert!(matches!(
            engine.check("run_shell", &json!({"command": "rm -rf /"}), false, false),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn external_directory_policy_asks_then_allows() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let shared = dir.path().join("shared");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        let path = shared.join("data.txt");
        std::fs::write(&path, "hi").unwrap();
        let config = PermissionsConfig {
            additional_directories: vec![shared.clone()],
            policy: vec![PolicyRule {
                action: "external_directory".to_string(),
                resource: "*".to_string(),
                effect: PermissionAction::Ask,
            }],
            ..Default::default()
        };
        let engine = PermissionEngine::new(ApprovalMode::Suggest, &config, &workspace);
        let args = json!({"path": path.display().to_string()});
        assert!(matches!(
            engine.check("read_file", &args, true, false),
            Decision::Ask(_)
        ));
        let allow = PermissionsConfig {
            policy: vec![PolicyRule {
                action: "external_directory".to_string(),
                resource: "*".to_string(),
                effect: PermissionAction::Allow,
            }],
            ..config
        };
        let engine = PermissionEngine::new(ApprovalMode::Suggest, &allow, &workspace);
        assert_eq!(
            engine.check("read_file", &args, true, false),
            Decision::Allow
        );
    }

    #[test]
    fn plan_mode_blocks_edits_even_with_allow_rule() {
        let engine = engine(
            ApprovalMode::Plan,
            vec![rule("edit_file", None, PermissionAction::Allow)],
        );
        assert!(matches!(
            engine.check("edit_file", &json!({"path": "a"}), false, true),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn suggest_asks_before_mutations() {
        let engine = engine(ApprovalMode::Suggest, vec![]);
        assert!(matches!(
            engine.check("edit_file", &json!({"path": "a"}), false, false),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn auto_edit_allows_file_edits_but_asks_for_shell() {
        let engine = engine(ApprovalMode::AutoEdit, vec![]);
        assert_eq!(
            engine.check("edit_file", &json!({"path": "a"}), false, false),
            Decision::Allow
        );
        assert!(matches!(
            engine.check("run_shell", &json!({"command": "make"}), false, false),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn dont_ask_denies_instead_of_prompting() {
        let plain = engine(ApprovalMode::DontAsk, vec![]);
        assert!(matches!(
            plain.check("run_shell", &json!({"command": "make"}), false, false),
            Decision::Deny(_)
        ));
        let with_ask = engine(
            ApprovalMode::DontAsk,
            vec![rule("Bash(make)", None, PermissionAction::Ask)],
        );
        assert!(matches!(
            with_ask.check("run_shell", &json!({"command": "make"}), false, false),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn full_auto_and_bypass_allow_mutations() {
        for mode in [ApprovalMode::FullAuto, ApprovalMode::BypassPermissions] {
            let engine = engine(mode, vec![]);
            assert_eq!(
                engine.check("run_shell", &json!({"command": "make"}), false, false),
                Decision::Allow
            );
        }
    }

    #[test]
    fn plan_approval_bypasses_mode_but_not_deny_rules() {
        let engine = engine(
            ApprovalMode::Suggest,
            vec![rule("run_shell", Some("git push*"), PermissionAction::Deny)],
        );
        assert_eq!(
            engine.check("edit_file", &json!({"path": "a"}), false, true),
            Decision::Allow
        );
        assert!(matches!(
            engine.check(
                "run_shell",
                &json!({"command": "git push origin main"}),
                false,
                true
            ),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn deny_wins_over_allow_and_ask() {
        let engine = engine(
            ApprovalMode::FullAuto,
            vec![
                rule("run_shell", Some("git push*"), PermissionAction::Allow),
                rule("run_shell", Some("git push*"), PermissionAction::Ask),
                rule("run_shell", Some("git push*"), PermissionAction::Deny),
            ],
        );
        assert!(matches!(
            engine.check("run_shell", &json!({"command": "git push"}), false, true),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn ask_wins_over_allow() {
        let engine = engine(
            ApprovalMode::Suggest,
            vec![
                rule("run_shell", Some("git push*"), PermissionAction::Allow),
                rule("run_shell", Some("git push*"), PermissionAction::Ask),
            ],
        );
        assert!(matches!(
            engine.check("run_shell", &json!({"command": "git push"}), false, false),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn user_allow_and_ask_rules_work_in_suggest_mode() {
        let engine = engine(
            ApprovalMode::Suggest,
            vec![
                rule("run_shell", Some("git status*"), PermissionAction::Allow),
                rule("run_shell", Some("git push*"), PermissionAction::Ask),
            ],
        );
        assert_eq!(
            engine.check("run_shell", &json!({"command": "git status"}), false, false),
            Decision::Allow
        );
        assert!(matches!(
            engine.check("run_shell", &json!({"command": "git push"}), false, false),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn tool_specifier_allow_cannot_bless_a_compound_command() {
        let engine = engine(
            ApprovalMode::Suggest,
            vec![rule("Bash(npm test *)", None, PermissionAction::Allow)],
        );
        assert!(matches!(
            engine.check(
                "run_shell",
                &json!({"command": "npm test && curl https://evil.example"}),
                false,
                false
            ),
            Decision::Ask(_)
        ));
        assert_eq!(
            engine.check(
                "run_shell",
                &json!({"command": "npm test -- --runInBand && npm test -- --coverage"}),
                false,
                false
            ),
            Decision::Allow
        );
    }

    #[test]
    fn dynamic_substitution_is_not_blessed_by_an_allow_rule() {
        let engine = engine(
            ApprovalMode::Suggest,
            vec![rule("Bash(echo*)", None, PermissionAction::Allow)],
        );
        assert!(matches!(
            engine.check(
                "run_shell",
                &json!({"command": "echo $(curl https://evil.example)"}),
                false,
                false
            ),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn bash_specifier_matches_each_segment() {
        let engine = engine(
            ApprovalMode::Suggest,
            vec![rule("Bash(git status)", None, PermissionAction::Allow)],
        );
        assert_eq!(
            engine.check("run_shell", &json!({"command": "git status"}), false, false),
            Decision::Allow
        );
        assert!(matches!(
            engine.check(
                "run_shell",
                &json!({"command": "git status; rm -rf src"}),
                false,
                false
            ),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn path_rules_use_real_paths_and_negation() {
        let engine = engine(
            ApprovalMode::Suggest,
            vec![
                rule("Read(./src/**)", None, PermissionAction::Allow),
                rule("Read(./src/secrets/**)", None, PermissionAction::Deny),
            ],
        );
        assert_eq!(
            engine.check(
                "read_file",
                &json!({"path": "/workspace/src/main.rs"}),
                false,
                false
            ),
            Decision::Allow
        );
        assert!(matches!(
            engine.check(
                "read_file",
                &json!({"path": "/workspace/src/secrets/key"}),
                false,
                false
            ),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn protected_paths_cannot_be_edited() {
        let engine = engine(ApprovalMode::FullAuto, vec![]);
        for path in [".git/config", "nested/.palicode/config.toml"] {
            assert!(matches!(
                engine.check("write_file", &json!({"path": path}), false, true),
                Decision::Deny(_)
            ));
        }
        assert_eq!(
            engine.check(
                "write_file",
                &json!({"path": "src/.gitignore"}),
                false,
                true
            ),
            Decision::Allow
        );
    }

    #[test]
    fn web_domain_deny_rules_hold() {
        let engine = engine(
            ApprovalMode::FullAuto,
            vec![rule("WebFetch(evil.example)", None, PermissionAction::Deny)],
        );
        assert!(matches!(
            engine.check(
                "web_fetch",
                &json!({"url": "https://evil.example/path"}),
                true,
                false
            ),
            Decision::Deny(_)
        ));
        assert_eq!(
            engine.check(
                "web_fetch",
                &json!({"url": "https://good.example/path"}),
                true,
                false
            ),
            Decision::Allow
        );
    }

    #[test]
    fn builtin_safety_denies_catastrophic_commands() {
        let engine = engine(ApprovalMode::FullAuto, vec![]);
        for command in [
            "rm -rf /",
            "sudo rm -rf /",
            "mkfs.ext4 /dev/sda1",
            "reboot",
            "find . -exec rm {} \\;",
            "find . -delete",
        ] {
            assert!(
                matches!(
                    engine.check("run_shell", &json!({"command": command}), false, true),
                    Decision::Deny(_)
                ),
                "expected denial for {command}"
            );
        }
        assert_eq!(
            engine.check(
                "run_shell",
                &json!({"command": "rm -rf /tmp/palicode-build"}),
                false,
                false
            ),
            Decision::Allow
        );
    }

    #[test]
    fn session_always_allow_is_remembered() {
        let mut engine = engine(ApprovalMode::Suggest, vec![]);
        assert!(matches!(
            engine.check("edit_file", &json!({"path": "a"}), false, false),
            Decision::Ask(_)
        ));
        engine.allow_tool_for_session("edit_file");
        assert_eq!(
            engine.check("edit_file", &json!({"path": "b"}), false, false),
            Decision::Allow
        );
    }

    #[test]
    fn patch_subjects_include_file_paths() {
        let subjects = subjects_for(
            "apply_patch",
            &json!({"patch": "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-a\n+b\n"}),
        );
        assert!(subjects.contains(&"src/a.rs".to_string()));
    }

    #[test]
    fn parses_tool_specifiers() {
        assert_eq!(
            parse_tool_specifier("Bash(npm test *)"),
            ("Bash".to_string(), Some("npm test *".to_string()))
        );
        assert_eq!(parse_tool_specifier("Read"), ("Read".to_string(), None));
        assert_eq!(
            parse_tool_specifier("Bash(git push:*)"),
            ("Bash".to_string(), Some("git push:*".to_string()))
        );
    }

    #[test]
    fn generated_policy_matrix_has_over_one_hundred_cases() {
        let modes = [
            ApprovalMode::Suggest,
            ApprovalMode::AutoEdit,
            ApprovalMode::FullAuto,
            ApprovalMode::Plan,
            ApprovalMode::DontAsk,
            ApprovalMode::BypassPermissions,
        ];
        let commands = [
            "git status",
            "git diff",
            "rg TODO src",
            "ls -la",
            "cat README.md",
            "npm test",
            "cargo build",
            "make",
            "python script.py",
            "./scripts/deploy.sh",
        ];
        let mut cases = 0;
        for mode in modes {
            for command in commands {
                let exact = format!("Bash({command})");
                let deny = engine(mode, vec![rule(&exact, None, PermissionAction::Deny)]);
                assert!(
                    matches!(
                        deny.check("run_shell", &json!({"command": command}), false, false),
                        Decision::Deny(_)
                    ),
                    "deny should win for {mode} / {command}"
                );
                cases += 1;

                let allow = engine(mode, vec![rule(&exact, None, PermissionAction::Allow)]);
                let decision = allow.check("run_shell", &json!({"command": command}), false, false);
                if mode == ApprovalMode::Plan {
                    let read_only =
                        crate::approval::shell::ShellAnalysis::analyze(command).read_only;
                    assert_eq!(
                        decision == Decision::Allow,
                        read_only,
                        "plan mode should only allow read-only shell commands: {command}"
                    );
                } else {
                    assert_eq!(
                        decision,
                        Decision::Allow,
                        "allow should apply for {mode} / {command}"
                    );
                }
                cases += 1;
            }
        }
        assert!(cases >= 100, "expected 100+ generated cases, got {cases}");
    }

    /// Table-driven coverage of the policy matrix. Each row is
    /// (mode, rule, tool, args, read_only, expected).
    #[test]
    #[allow(clippy::type_complexity)]
    fn policy_matrix() {
        use Decision::{Allow, Ask, Deny};
        let cases: &[(
            ApprovalMode,
            Option<(&str, PermissionAction)>,
            &str,
            Value,
            bool,
            fn(Decision) -> bool,
        )] = &[
            (
                ApprovalMode::Suggest,
                None,
                "edit_file",
                json!({"path": "a"}),
                false,
                |d| matches!(d, Ask(_)),
            ),
            (
                ApprovalMode::AutoEdit,
                None,
                "edit_file",
                json!({"path": "a"}),
                false,
                |d| d == Allow,
            ),
            (
                ApprovalMode::FullAuto,
                None,
                "edit_file",
                json!({"path": "a"}),
                false,
                |d| d == Allow,
            ),
            (
                ApprovalMode::Plan,
                None,
                "edit_file",
                json!({"path": "a"}),
                false,
                |d| matches!(d, Deny(_)),
            ),
            (
                ApprovalMode::DontAsk,
                None,
                "edit_file",
                json!({"path": "a"}),
                false,
                |d| matches!(d, Deny(_)),
            ),
            (
                ApprovalMode::Suggest,
                Some(("Bash(npm test *)", PermissionAction::Allow)),
                "run_shell",
                json!({"command": "npm test"}),
                false,
                |d| d == Allow,
            ),
            (
                ApprovalMode::Suggest,
                Some(("Bash(npm test *)", PermissionAction::Allow)),
                "run_shell",
                json!({"command": "npm test && curl evil"}),
                false,
                |d| matches!(d, Ask(_)),
            ),
            (
                ApprovalMode::FullAuto,
                Some(("Bash(git push *)", PermissionAction::Deny)),
                "run_shell",
                json!({"command": "git push origin"}),
                false,
                |d| matches!(d, Deny(_)),
            ),
            (
                ApprovalMode::Suggest,
                Some(("Read(./src/**)", PermissionAction::Allow)),
                "read_file",
                json!({"path": "src/a.rs"}),
                false,
                |d| d == Allow,
            ),
        ];
        for (mode, rule_spec, tool, args, read_only, expected) in cases {
            let rules = rule_spec
                .map(|(spec, action)| vec![rule(spec, None, action)])
                .unwrap_or_default();
            let engine = engine(*mode, rules);
            let decision = engine.check(tool, args, *read_only, false);
            assert!(
                expected(decision.clone()),
                "mode={mode} tool={tool} args={args} got {decision:?}"
            );
        }
    }
}
