//! Durable-in-session todo list used by agents to plan multi-step work.

use super::{Tool, ToolContext, ToolOutput, schema_object};
use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TodoItem {
    pub content: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_form: Option<String>,
}

impl TodoItem {
    pub fn marker(&self) -> &'static str {
        match self.status.as_str() {
            "completed" => "[x]",
            "in_progress" => "[>]",
            _ => "[ ]",
        }
    }
}

/// Render a list for `/todos`, the TUI, and tool results.
pub fn render_list(todos: &[TodoItem]) -> String {
    if todos.is_empty() {
        return "No todos yet.".to_string();
    }
    let done = todos
        .iter()
        .filter(|todo| todo.status == "completed")
        .count();
    let mut output = format!("Todos ({done}/{} done)\n", todos.len());
    for todo in todos {
        output.push_str(&format!("  {} {}\n", todo.marker(), todo.content));
    }
    output.trim_end().to_string()
}

pub struct TodoWrite;
pub struct TodoRead;

#[async_trait]
impl Tool for TodoWrite {
    fn name(&self) -> &'static str {
        "todo_write"
    }

    fn description(&self) -> &'static str {
        "Replace the session todo list. Use this for multi-step work: keep exactly one item \
         in_progress, mark items completed as soon as they are done, and update the list when \
         the plan changes. Send the complete list every time."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "todos": {
                    "type": "array",
                    "description": "The complete todo list.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "content": {"type": "string", "description": "Imperative task description."},
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "completed"],
                                "description": "Current status."
                            },
                            "activeForm": {
                                "type": "string",
                                "description": "Present-continuous label shown while in progress."
                            }
                        },
                        "required": ["content", "status"]
                    }
                }
            }),
            &["todos"],
        )
    }

    fn category(&self) -> super::ToolCategory {
        super::ToolCategory::Agent
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let values = args
            .get("todos")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("todos must be an array"))?;
        let mut todos = Vec::with_capacity(values.len());
        for value in values {
            let content = value
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if content.is_empty() {
                bail!("todo content must not be empty");
            }
            let status = value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("pending")
                .to_string();
            if !matches!(status.as_str(), "pending" | "in_progress" | "completed") {
                bail!("invalid todo status '{status}'");
            }
            let active_form = value
                .get("activeForm")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string);
            todos.push(TodoItem {
                content,
                status,
                active_form,
            });
        }
        let active = todos
            .iter()
            .filter(|todo| todo.status == "in_progress")
            .count();
        if active > 1 {
            bail!("only one todo may be in_progress (found {active})");
        }
        let summary = render_list(&todos);
        if let Ok(mut guard) = ctx.todos.lock() {
            *guard = todos;
        }
        Ok(ToolOutput::text(summary))
    }
}

#[async_trait]
impl Tool for TodoRead {
    fn name(&self) -> &'static str {
        "todo_read"
    }

    fn description(&self) -> &'static str {
        "Read the current session todo list."
    }

    fn schema(&self) -> Value {
        schema_object(json!({}), &[])
    }

    fn read_only(&self) -> bool {
        true
    }

    fn category(&self) -> super::ToolCategory {
        super::ToolCategory::Agent
    }

    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let todos = ctx
            .todos
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        Ok(ToolOutput::text(render_list(&todos)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ToolsConfig;
    use crate::tools::ToolRegistry;
    use serde_json::json;
    use tempfile::tempdir;

    fn context() -> ToolContext {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        // Keep the tempdir alive for the duration of the test.
        std::mem::forget(dir);
        ctx
    }

    #[tokio::test]
    async fn writes_and_reads_todos() {
        let ctx = context();
        let output = TodoWrite
            .execute(
                json!({"todos": [
                    {"content": "read code", "status": "completed"},
                    {"content": "write test", "status": "in_progress", "activeForm": "writing test"},
                    {"content": "run tests", "status": "pending"}
                ]}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(output.content.contains("[x] read code"));
        assert!(output.content.contains("[>] write test"));
        let read = TodoRead.execute(json!({}), &ctx).await.unwrap();
        assert!(read.content.contains("Todos (1/3 done)"));
    }

    #[tokio::test]
    async fn rejects_multiple_in_progress_items() {
        let ctx = context();
        let err = TodoWrite
            .execute(
                json!({"todos": [
                    {"content": "one", "status": "in_progress"},
                    {"content": "two", "status": "in_progress"}
                ]}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("only one todo"));
    }

    #[test]
    fn registry_exposes_todo_tools() {
        let registry = ToolRegistry::with_defaults();
        assert!(registry.get("todo_write").is_some());
        assert!(registry.get("todo_read").is_some());
    }
}
