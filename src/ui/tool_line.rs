//! Human-readable one-line summaries for tool calls.
//!
//! Raw JSON arguments are never shown in the default transcript: each tool gets
//! an intent label (`Read(path)`, `Bash(command)`, …) plus a short detail.

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolKind {
    Read,
    Write,
    Edit,
    List,
    Search,
    Glob,
    Shell,
    Test,
    Git,
    Web,
    Task,
    Todo,
    Lsp,
    Mcp,
    #[default]
    Other,
}

#[derive(Debug, Clone, Default)]
pub struct ToolSummary {
    pub kind: ToolKind,
    pub title: String,
    pub detail: Option<String>,
}

impl ToolSummary {
    pub fn new(name: &str, arguments: &str) -> Self {
        let args: Option<Value> = serde_json::from_str(arguments).ok();
        let get = |key: &str| -> Option<String> {
            args.as_ref()
                .and_then(|value| value.get(key))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        let title = match name {
            "read_file" => format!("Read({})", short_path(&get("path").unwrap_or_default())),
            "write_file" => format!("Write({})", short_path(&get("path").unwrap_or_default())),
            "edit_file" | "multi_edit" => {
                format!("Edit({})", short_path(&get("path").unwrap_or_default()))
            }
            "apply_patch" => "Edit(patch)".to_string(),
            "list_dir" => format!("List({})", short_path(&get("path").unwrap_or_default())),
            "grep" => format!(
                "Grep(\"{}\")",
                truncate(&get("pattern").unwrap_or_default(), 32)
            ),
            "glob" => format!(
                "Glob(\"{}\")",
                truncate(&get("pattern").unwrap_or_default(), 32)
            ),
            "run_shell" => format!(
                "Bash({})",
                truncate(&get("command").unwrap_or_default().replace('\n', " "), 44)
            ),
            "test_runner" => format!(
                "Test({})",
                truncate(&get("command").unwrap_or_default().replace('\n', " "), 44)
            ),
            "git_commit" => format!(
                "Git(commit \"{}\")",
                truncate(&get("message").unwrap_or_default(), 32)
            ),
            name if name.starts_with("git_") => {
                format!("Git({})", name.trim_start_matches("git_").replace('_', " "))
            }
            "web_fetch" => format!("Fetch({})", host_of(&get("url").unwrap_or_default())),
            "task" => format!(
                "Task({})",
                truncate(
                    &get("description")
                        .or_else(|| get("prompt"))
                        .unwrap_or_default(),
                    36
                )
            ),
            "task_dag" => "Tasks(dag)".to_string(),
            "todo_write" | "todo_read" => "Todos".to_string(),
            name if name.starts_with("lsp_") => format!(
                "LSP({} {})",
                name.trim_start_matches("lsp_").replace('_', " "),
                short_path(&get("path").unwrap_or_default())
            ),
            name if name.starts_with("mcp") => format!("MCP({name})"),
            _ => {
                let first = get("path")
                    .or_else(|| get("command"))
                    .or_else(|| get("query"))
                    .or_else(|| get("pattern"))
                    .unwrap_or_default();
                if first.is_empty() {
                    name.to_string()
                } else {
                    format!("{name}({})", truncate(&first, 40))
                }
            }
        };
        let kind = match name {
            "read_file" => ToolKind::Read,
            "write_file" => ToolKind::Write,
            "edit_file" | "multi_edit" | "apply_patch" => ToolKind::Edit,
            "list_dir" => ToolKind::List,
            "grep" => ToolKind::Search,
            "glob" => ToolKind::Glob,
            "run_shell" => ToolKind::Shell,
            "test_runner" => ToolKind::Test,
            name if name.starts_with("git_") => ToolKind::Git,
            "web_fetch" => ToolKind::Web,
            "task" | "task_dag" => ToolKind::Task,
            "todo_write" | "todo_read" => ToolKind::Todo,
            name if name.starts_with("lsp_") => ToolKind::Lsp,
            name if name.starts_with("mcp") => ToolKind::Mcp,
            _ => ToolKind::Other,
        };
        Self {
            kind,
            title,
            detail: None,
        }
    }

    /// Update the right-aligned detail from a finished tool result.
    pub fn finish(
        &mut self,
        output: &str,
        is_error: bool,
        duration_ms: Option<u128>,
        exit_code: Option<i64>,
    ) {
        let duration = duration_ms
            .map(|ms| {
                if ms < 1_000 {
                    format!("{ms}ms")
                } else {
                    format!("{:.1}s", ms as f64 / 1000.0)
                }
            })
            .unwrap_or_default();
        let lines = output.lines().count();
        self.detail = Some(match self.kind {
            ToolKind::Shell | ToolKind::Test | ToolKind::Git => {
                let code = match exit_code {
                    Some(-1) => " · timed out".to_string(),
                    Some(-2) => " · signal".to_string(),
                    Some(code) => format!(" · exit {code}"),
                    None => String::new(),
                };
                if duration.is_empty() {
                    format!("{lines} lines{code}")
                } else {
                    format!("{duration}{code}")
                }
            }
            ToolKind::Edit | ToolKind::Write => {
                if is_error {
                    "failed".to_string()
                } else if lines > 0 {
                    format!("{lines} lines")
                } else {
                    "done".to_string()
                }
            }
            _ => {
                if is_error {
                    "failed".to_string()
                } else if lines > 1 {
                    format!("{lines} lines")
                } else if !duration.is_empty() {
                    duration
                } else {
                    "done".to_string()
                }
            }
        });
    }

    pub fn running_detail(elapsed_ms: u128) -> String {
        if elapsed_ms < 1_000 {
            "running".to_string()
        } else {
            format!("running {:.1}s", elapsed_ms as f64 / 1000.0)
        }
    }
}

fn short_path(path: &str) -> String {
    if path.is_empty() {
        return "…".to_string();
    }
    let path = path.replace('\\', "/");
    if path.len() <= 48 {
        return path;
    }
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() >= 3 {
        format!("{}/…/{}", parts[0], parts[parts.len() - 1])
    } else {
        truncate(&path, 48)
    }
}

fn host_of(url: &str) -> String {
    url.split("://")
        .nth(1)
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or(url)
        .to_string()
}

fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_and_edit_are_intent_labels() {
        let summary = ToolSummary::new("read_file", r#"{"path":"src/ui/app.rs"}"#);
        assert_eq!(summary.title, "Read(src/ui/app.rs)");
        assert_eq!(summary.kind, ToolKind::Read);

        let summary = ToolSummary::new("run_shell", r#"{"command":"cargo test --lib"}"#);
        assert_eq!(summary.title, "Bash(cargo test --lib)");
        assert_eq!(summary.kind, ToolKind::Shell);
    }

    #[test]
    fn malformed_arguments_do_not_panic() {
        let summary = ToolSummary::new("unknown_tool", "{not json");
        assert_eq!(summary.title, "unknown_tool");
    }

    #[test]
    fn shell_detail_keeps_exit_code() {
        let mut summary = ToolSummary::new("run_shell", r#"{"command":"true"}"#);
        summary.finish("ok", false, Some(1_250), Some(0));
        assert_eq!(summary.detail.as_deref(), Some("1.2s · exit 0"));
    }
}
