//! Structured status-line payloads and the built-in segment renderer.

use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// Best-effort branch and repository root. Never fails; an empty branch means
/// the directory is not a git worktree.
pub fn git_info(cwd: &Path) -> (String, String) {
    let branch = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default();
    let root = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default();
    (branch, root)
}

/// Render the configured built-in segments. Unknown segments are ignored.
pub fn render(payload: &Value, segments: &[String]) -> String {
    let mut parts = Vec::new();
    for segment in segments {
        match segment.trim() {
            "mode" => {
                if let Some(mode) = payload.get("mode").and_then(Value::as_str) {
                    parts.push(mode.to_string());
                }
            }
            "model" => {
                if let Some(model) = payload.pointer("/model/id").and_then(Value::as_str) {
                    parts.push(model.to_string());
                }
            }
            "cwd" => {
                if let Some(cwd) = payload.get("cwd").and_then(Value::as_str) {
                    let name = Path::new(cwd)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(cwd);
                    parts.push(name.to_string());
                }
            }
            "git" => {
                if let Some(branch) = payload.pointer("/workspace/branch").and_then(Value::as_str)
                    && !branch.is_empty()
                {
                    parts.push(branch.to_string());
                }
            }
            "context" => {
                if let Some(percent) = payload
                    .pointer("/context_window/used_percentage")
                    .and_then(Value::as_u64)
                {
                    parts.push(format!("ctx {percent}%"));
                }
            }
            "cost" => {
                if let Some(cost) = payload
                    .pointer("/cost/total_cost_usd")
                    .and_then(Value::as_f64)
                {
                    parts.push(format!("${cost:.2}"));
                }
            }
            "agents" => {
                if let Some(running) = payload.pointer("/agents/running").and_then(Value::as_u64) {
                    parts.push(format!("agents {running}"));
                }
            }
            "plan" => {
                if let Some(state) = payload.get("plan_state").and_then(Value::as_str)
                    && state != "inactive"
                {
                    parts.push(format!("plan:{state}"));
                }
            }
            "turn" => {
                if let Some(ms) = payload.pointer("/turn/elapsed_ms").and_then(Value::as_u64) {
                    parts.push(format!("{}s", ms / 1000));
                }
            }
            other if !other.is_empty() => parts.push(other.to_string()),
            _ => {}
        }
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_known_segments() {
        let payload = json!({
            "cwd": "/work/palicode",
            "mode": "auto-edit",
            "model": {"id": "gpt-5.1"},
            "workspace": {"branch": "main"},
            "context_window": {"used_percentage": 42},
            "cost": {"total_cost_usd": 0.42},
            "agents": {"running": 2},
        });
        let line = render(
            &payload,
            &[
                "mode".into(),
                "model".into(),
                "git".into(),
                "context".into(),
                "cost".into(),
                "agents".into(),
            ],
        );
        assert_eq!(
            line,
            "auto-edit · gpt-5.1 · main · ctx 42% · $0.42 · agents 2"
        );
    }
}
