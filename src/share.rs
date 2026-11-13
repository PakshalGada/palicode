//! Session sharing/export in Markdown and JSON.

use crate::provider::Message;
use crate::provider::types::Role;
use crate::state::SessionRecord;
use anyhow::{Context, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ShareFormat {
    Markdown,
    Json,
}

pub fn markdown(session: &SessionRecord, messages: &[Message]) -> String {
    let mut output = String::new();
    output.push_str(&format!("# {}\n\n", session.title));
    output.push_str(&format!("- session: `{}`\n", session.id));
    output.push_str(&format!("- provider: `{}`\n", session.provider));
    output.push_str(&format!("- model: `{}`\n", session.model));
    output.push_str(&format!("- cwd: `{}`\n", session.cwd));
    output.push_str(&format!("- turns: {}\n", session.turns));
    output.push_str(&format!("- messages: {}\n\n", messages.len()));
    output.push_str("---\n\n");

    for message in messages {
        let role = match message.role {
            Role::System => "System",
            Role::User => "User",
            Role::Assistant => "Assistant",
            Role::Tool => "Tool result",
        };
        output.push_str(&format!("### {role}\n\n"));
        if let Some(content) = message.content.as_deref()
            && !content.trim().is_empty()
        {
            output.push_str(content);
            output.push_str("\n\n");
        }
        if !message.tool_calls.is_empty() {
            output.push_str("**Tool calls**\n\n");
            for call in &message.tool_calls {
                output.push_str(&format!(
                    "- `{}` `{}`\n",
                    call.name,
                    crate::redact::redact(&call.arguments)
                ));
            }
            output.push('\n');
        }
        for image in &message.images {
            output.push_str(&format!(
                "_image attachment: {} ({} base64 chars)_\n\n",
                image.mime,
                image.data_base64.len()
            ));
        }
    }

    crate::redact::redact(&output)
}

pub fn json(session: &SessionRecord, messages: &[Message]) -> Result<String> {
    let value = serde_json::json!({
        "session": {
            "id": session.id,
            "title": session.title,
            "provider": session.provider,
            "model": session.model,
            "cwd": session.cwd,
            "turns": session.turns,
            "created_at": session.created_at,
            "updated_at": session.updated_at,
        },
        "messages": messages,
    });
    let text = serde_json::to_string_pretty(&value).context("cannot encode session JSON")?;
    Ok(crate::redact::redact(&text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{Message, ToolCall};
    use crate::state::{SESSION_IDLE, SessionRecord};
    use serde_json::Value;

    fn session() -> SessionRecord {
        SessionRecord {
            id: "session-1".to_string(),
            title: "Fix the parser".to_string(),
            provider: "anthropic".to_string(),
            model: "claude-sonnet-4-5".to_string(),
            cwd: "/tmp/project".to_string(),
            status: SESSION_IDLE.to_string(),
            turns: 2,
            created_at: 1,
            updated_at: 2,
        }
    }

    fn messages() -> Vec<Message> {
        vec![
            Message::user("find the bug"),
            Message::assistant(
                Some("I will inspect the parser.".to_string()),
                vec![ToolCall {
                    id: "t1".to_string(),
                    name: "read_file".to_string(),
                    arguments: r#"{"path":"src/parser.rs"}"#.to_string(),
                }],
            ),
            Message::tool_result("t1", "fn parse() {}"),
        ]
    }

    #[test]
    fn markdown_includes_session_and_transcript() {
        let text = markdown(&session(), &messages());
        assert!(text.contains("# Fix the parser"));
        assert!(text.contains("session-1"));
        assert!(text.contains("claude-sonnet-4-5"));
        assert!(text.contains("### User"));
        assert!(text.contains("find the bug"));
        assert!(text.contains("### Assistant"));
        assert!(text.contains("### Tool result"));
        assert!(text.contains("read_file"));
        assert!(text.contains("src/parser.rs"));
    }

    #[test]
    fn json_round_trips_session_and_messages() {
        let text = json(&session(), &messages()).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["session"]["id"], "session-1");
        assert_eq!(value["session"]["title"], "Fix the parser");
        assert_eq!(value["messages"].as_array().unwrap().len(), 3);
        assert_eq!(value["messages"][0]["role"], "user");
        assert_eq!(value["messages"][0]["content"], "find the bug");
    }

    #[test]
    fn redacts_secrets_before_sharing() {
        let messages = vec![Message::user("api_key = \"sk-secret-value-1234567890\"")];
        let text = markdown(&session(), &messages);
        assert!(!text.contains("sk-secret-value-1234567890"));
        assert!(text.contains("REDACTED") || text.contains("[redacted]"));
    }
}
