//! Hook engine for lifecycle automation.
//!
//! Hooks are shell commands configured under `[[hooks.rules]]`. Each command
//! receives a JSON payload on stdin, has a timeout, and can block/continue via
//! exit code 2 or a JSON `{"decision":"block","reason":"..."}` response.

use crate::config::{HookEvent, HookRule, HooksConfig};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Debug, Clone, Default)]
pub struct HookOutcome {
    pub blocked: bool,
    pub reason: Option<String>,
    pub messages: Vec<String>,
    pub timed_out: Vec<String>,
    /// PreToolUse: replacement arguments for the tool call.
    pub updated_input: Option<Value>,
    /// Extra model-facing context injected after the event.
    pub additional_context: Option<String>,
    /// PostToolUse: replacement text for the model-visible result.
    pub replace_output: Option<String>,
    /// A timeout or transport failure should block the operation.
    pub fail_closed: bool,
}

impl HookOutcome {
    pub fn summary(&self) -> Option<String> {
        if self.messages.is_empty() {
            self.reason.clone()
        } else if let Some(reason) = &self.reason {
            Some(format!("{reason}\n{}", self.messages.join("\n")))
        } else {
            Some(self.messages.join("\n"))
        }
    }
}

#[derive(Debug, Clone)]
pub struct HookEngine {
    config: HooksConfig,
    cwd: PathBuf,
    shell: String,
}

impl HookEngine {
    pub fn new(config: &HooksConfig, cwd: impl Into<PathBuf>, shell: impl Into<String>) -> Self {
        Self {
            config: config.clone(),
            cwd: cwd.into(),
            shell: shell.into(),
        }
    }

    pub fn summary(&self) -> String {
        if !self.config.enabled {
            return "Hooks are disabled.".to_string();
        }
        if self.config.rules.is_empty() {
            return "No hooks configured.".to_string();
        }
        let mut lines = Vec::new();
        for rule in &self.config.rules {
            lines.push(format!(
                "{:<18} {:<22} timeout={}s  {}",
                rule.event.as_str(),
                rule.matcher.as_deref().unwrap_or("*"),
                rule.timeout_secs,
                rule.command
            ));
        }
        lines.join("\n")
    }

    pub fn rules_for<'a>(
        &'a self,
        event: HookEvent,
        subject: Option<&'a str>,
    ) -> impl Iterator<Item = &'a HookRule> + 'a {
        self.config.rules.iter().filter(move |rule| {
            rule.event == event
                && match (&rule.matcher, subject) {
                    (None, _) => true,
                    (Some(_), None) => true,
                    (Some(pattern), Some(subject)) => glob_matches(pattern, subject),
                }
        })
    }

    pub async fn run(
        &self,
        event: HookEvent,
        subject: Option<&str>,
        mut payload: Value,
    ) -> HookOutcome {
        let mut outcome = HookOutcome::default();
        if !self.config.enabled {
            return outcome;
        }
        if let Some(object) = payload.as_object_mut() {
            object.insert("event".to_string(), json!(event.as_str()));
            object.insert("cwd".to_string(), json!(self.cwd.display().to_string()));
            if let Some(subject) = subject {
                object.insert("subject".to_string(), json!(subject));
            }
        }
        let rules: Vec<HookRule> = self.rules_for(event, subject).cloned().collect();
        for rule in rules {
            match self.run_one(&rule, &payload).await {
                Ok(result) => {
                    if result.blocked && outcome.reason.is_none() {
                        outcome.reason = result.reason.clone();
                    }
                    outcome.blocked |= result.blocked;
                    outcome.messages.extend(result.messages);
                    if outcome.updated_input.is_none() {
                        outcome.updated_input = result.updated_input;
                    }
                    if outcome.additional_context.is_none() {
                        outcome.additional_context = result.additional_context;
                    }
                    if outcome.replace_output.is_none() {
                        outcome.replace_output = result.replace_output;
                    }
                    outcome.fail_closed |= result.fail_closed;
                }
                Err(err) => {
                    let message = format!(
                        "hook {} failed for {}: {err:#}",
                        rule.command,
                        event.as_str()
                    );
                    if rule.fail_closed
                        || matches!(event, HookEvent::PreToolUse | HookEvent::UserPromptSubmit)
                    {
                        outcome.blocked = true;
                        if outcome.reason.is_none() {
                            outcome.reason = Some(message.clone());
                        }
                    }
                    outcome.messages.push(message);
                }
            }
        }
        outcome
    }

    async fn run_one(&self, rule: &HookRule, payload: &Value) -> Result<HookOutcome> {
        if rule.kind.eq_ignore_ascii_case("http") {
            return self.run_http(rule, payload).await;
        }
        let mut child = Command::new(&self.shell)
            .args(crate::tools::shell_state::shell_args(
                &self.shell,
                &rule.command,
            ))
            .current_dir(&self.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("cannot start hook: {}", rule.command))?;
        if let Some(mut stdin) = child.stdin.take() {
            let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
            let _ = stdin.write_all(&body).await;
            let _ = stdin.write_all(b"\n").await;
            let _ = stdin.shutdown().await;
        }
        let timeout = Duration::from_secs(rule.timeout_secs.clamp(1, 600));
        let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(result) => result.context("cannot wait for hook")?,
            Err(_) => {
                let mut outcome = HookOutcome::default();
                outcome.timed_out.push(rule.command.clone());
                let message = format!(
                    "hook timed out after {}s and was killed: {}",
                    timeout.as_secs(),
                    rule.command
                );
                outcome.messages.push(message.clone());
                outcome.fail_closed = rule.fail_closed;
                // A hung hook is always a failure; fail_closed only controls
                // whether transport errors also block.
                outcome.blocked = true;
                outcome.reason = Some(message);
                return Ok(outcome);
            }
        };
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let mut outcome = HookOutcome::default();
        let mut text = stdout.clone();
        if let Ok(json) = serde_json::from_str::<Value>(&stdout) {
            apply_json(&mut outcome, &json, rule.fail_closed);
            text.clear();
        }
        if output.status.code() == Some(2) {
            outcome.blocked = true;
        }
        if outcome.reason.is_none() && outcome.blocked {
            let reason = if !text.is_empty() {
                text.clone()
            } else if !stderr.is_empty() {
                stderr.clone()
            } else {
                format!("hook exited with status 2: {}", rule.command)
            };
            outcome.reason = Some(reason);
        }
        if !text.is_empty() && !outcome.blocked {
            outcome.messages.push(text);
        }
        if !stderr.is_empty() && !outcome.blocked {
            outcome.messages.push(stderr);
        }
        Ok(outcome)
    }

    async fn run_http(&self, rule: &HookRule, payload: &Value) -> Result<HookOutcome> {
        if rule.url.trim().is_empty() {
            anyhow::bail!("http hook has no url");
        }
        let client = reqwest::Client::new();
        let mut request = client
            .post(rule.url.trim())
            .timeout(Duration::from_secs(rule.timeout_secs.clamp(1, 600)))
            .json(payload);
        for (key, value) in &rule.headers {
            request = request.header(key, value);
        }
        let response = request.send().await.context("http hook request failed")?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let mut outcome = HookOutcome::default();
        if let Ok(json) = serde_json::from_str::<Value>(&body) {
            apply_json(&mut outcome, &json, rule.fail_closed);
        }
        if !status.is_success() {
            let message = format!("http hook {} returned {}", rule.url, status.as_u16());
            outcome.messages.push(message.clone());
            outcome.fail_closed = rule.fail_closed;
            if rule.fail_closed {
                outcome.blocked = true;
                outcome.reason = Some(message);
            }
        } else if outcome.messages.is_empty() && !body.trim().is_empty() && outcome.reason.is_none()
        {
            outcome.messages.push(body.trim().to_string());
        }
        Ok(outcome)
    }
}

fn apply_json(outcome: &mut HookOutcome, json: &Value, fail_closed: bool) {
    let decision = json.get("decision").and_then(Value::as_str);
    if matches!(decision, Some("block" | "deny"))
        || json.get("continue").and_then(Value::as_bool) == Some(false)
    {
        outcome.blocked = true;
    }
    if decision == Some("ask") {
        outcome.blocked = true;
        outcome.reason = Some(
            json.get("reason")
                .and_then(Value::as_str)
                .unwrap_or("hook requested approval")
                .to_string(),
        );
    }
    if let Some(reason) = json.get("reason").and_then(Value::as_str) {
        outcome.reason = Some(reason.to_string());
    }
    if let Some(message) = json.get("systemMessage").and_then(Value::as_str) {
        outcome.messages.push(message.to_string());
    }
    outcome.updated_input = json
        .get("updated_input")
        .or_else(|| json.get("updatedInput"))
        .cloned();
    outcome.additional_context = json
        .get("additional_context")
        .or_else(|| json.get("additionalContext"))
        .and_then(Value::as_str)
        .map(str::to_string);
    outcome.replace_output = json
        .get("replace_output")
        .or_else(|| json.get("replaceOutput"))
        .and_then(Value::as_str)
        .map(str::to_string);
    outcome.fail_closed = fail_closed
        || json
            .get("fail_closed")
            .or_else(|| json.get("failClosed"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
}

fn glob_matches(pattern: &str, value: &str) -> bool {
    pattern.split(['|', ',']).any(|part| {
        let part = part.trim();
        globset::GlobBuilder::new(part)
            .literal_separator(false)
            .backslash_escape(false)
            .build()
            .map(|glob| glob.compile_matcher().is_match(value))
            .unwrap_or(false)
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::{HookEvent, HookRule};
    use tempfile::tempdir;

    fn engine(command: &str, event: HookEvent, matcher: Option<&str>) -> HookEngine {
        let config = HooksConfig {
            enabled: true,
            rules: vec![HookRule {
                event,
                matcher: matcher.map(str::to_string),
                kind: "command".to_string(),
                command: command.to_string(),
                url: String::new(),
                fail_closed: false,
                headers: Default::default(),
                timeout_secs: 5,
            }],
        };
        HookEngine::new(&config, "/tmp", "/bin/sh")
    }

    #[tokio::test]
    async fn exit_code_two_blocks_with_stdin_payload() {
        let engine = engine(
            "read line; case \"$line\" in *blocked.rs*) echo 'files ending in blocked.rs are forbidden'; exit 2;; esac",
            HookEvent::PreToolUse,
            Some("edit_file"),
        );
        let outcome = engine
            .run(
                HookEvent::PreToolUse,
                Some("edit_file"),
                json!({"tool_input": {"path": "blocked.rs"}}),
            )
            .await;
        assert!(outcome.blocked);
        assert!(outcome.reason.unwrap().contains("forbidden"));
    }

    #[tokio::test]
    async fn matcher_filters_tools() {
        let engine = engine("exit 2", HookEvent::PreToolUse, Some("write_file"));
        let outcome = engine
            .run(HookEvent::PreToolUse, Some("read_file"), json!({}))
            .await;
        assert!(!outcome.blocked);
    }

    #[tokio::test]
    async fn json_decision_can_block_stop() {
        let engine = engine(
            "echo '{\"decision\":\"block\",\"reason\":\"tests are failing\"}'",
            HookEvent::Stop,
            None,
        );
        let outcome = engine.run(HookEvent::Stop, None, json!({})).await;
        assert!(outcome.blocked);
        assert_eq!(outcome.reason.as_deref(), Some("tests are failing"));
    }

    #[test]
    fn json_hook_output_can_rewrite_and_extend() {
        let mut outcome = HookOutcome::default();
        apply_json(
            &mut outcome,
            &json!({
                "decision": "allow",
                "updated_input": {"path": "safe.rs"},
                "additional_context": "remember this",
                "replace_output": "redacted",
                "fail_closed": true
            }),
            false,
        );
        assert!(!outcome.blocked);
        assert_eq!(outcome.updated_input.unwrap()["path"], "safe.rs");
        assert_eq!(outcome.additional_context.as_deref(), Some("remember this"));
        assert_eq!(outcome.replace_output.as_deref(), Some("redacted"));
        assert!(outcome.fail_closed);
    }

    #[tokio::test]
    async fn timeouts_kill_hung_hooks() {
        let dir = tempdir().unwrap();
        let config = HooksConfig {
            enabled: true,
            rules: vec![HookRule {
                event: HookEvent::PreToolUse,
                matcher: None,
                kind: "command".to_string(),
                command: "sleep 10".to_string(),
                url: String::new(),
                fail_closed: false,
                headers: Default::default(),
                timeout_secs: 1,
            }],
        };
        let engine = HookEngine::new(&config, dir.path(), "/bin/sh");
        let started = std::time::Instant::now();
        let outcome = engine.run(HookEvent::PreToolUse, None, json!({})).await;
        assert!(outcome.blocked);
        assert!(started.elapsed() < Duration::from_secs(4));
    }
}
