//! `palicode record` — turn a finished session into a reviewable skill.

use crate::provider::Message;
use crate::provider::types::Role;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

pub struct RecordOptions {
    pub session: Option<String>,
    pub name: Option<String>,
    pub output: Option<PathBuf>,
    pub force: bool,
    pub json: bool,
}

pub fn run(cwd: &Path, options: RecordOptions) -> Result<i32> {
    let store = crate::state::StateStore::open()
        .context("durable state is required to record a session")?;
    let session = match options.session {
        Some(id) => store
            .get_session(&id)?
            .with_context(|| format!("unknown session '{id}'"))?,
        None => store
            .list_sessions_for_cwd(&cwd.display().to_string())?
            .into_iter()
            .next()
            .context("no sessions found for this project")?,
    };
    let messages = store.load_messages(&session.id)?;
    if messages.is_empty() {
        bail!("session '{}' has no messages", session.id);
    }
    let name = options
        .name
        .map(|name| slug(&name))
        .unwrap_or_else(|| format!("recorded-{}", &session.id[..session.id.len().min(8)]));
    let target = options
        .output
        .unwrap_or_else(|| cwd.join(".palicode").join("skills").join(&name));
    if target.exists() && !options.force {
        bail!(
            "{} already exists (use --force to replace)",
            target.display()
        );
    }
    let (skill, tests, transcript) = generate(&name, &session.title, &messages);
    std::fs::create_dir_all(target.join("fixtures"))?;
    std::fs::write(target.join("SKILL.md"), skill)?;
    std::fs::write(target.join("tests.toml"), tests)?;
    std::fs::write(target.join("fixtures").join("transcript.md"), transcript)?;
    if options.json {
        println!(
            "{}",
            serde_json::json!({
                "name": name,
                "session": session.id,
                "path": target.display().to_string(),
                "messages": messages.len(),
            })
        );
    } else {
        println!("recorded skill: {}", target.join("SKILL.md").display());
        println!("session: {} ({} messages)", session.id, messages.len());
        println!("review and edit SKILL.md before invoking /{name}");
    }
    Ok(0)
}

fn generate(name: &str, title: &str, messages: &[Message]) -> (String, String, String) {
    let mut tools: Vec<String> = Vec::new();
    let mut steps = Vec::new();
    let mut transcript = format!("# Transcript: {title}\n\n");
    let mut request = String::new();
    for message in messages {
        let role = match message.role {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        };
        transcript.push_str(&format!("## {role}\n"));
        if let Some(content) = &message.content {
            transcript.push_str(content);
            transcript.push('\n');
            if role == "user" && request.is_empty() {
                request = content.trim().to_string();
            }
        }
        for call in &message.tool_calls {
            transcript.push_str(&format!(
                "\n- tool `{}` `{}`\n",
                call.name,
                crate::util::text::one_line(&call.arguments, 400)
            ));
            if !tools.contains(&call.name) {
                tools.push(call.name.clone());
            }
            steps.push(format!(
                "{}. `{}` with `{}`",
                steps.len() + 1,
                call.name,
                crate::util::text::one_line(&call.arguments, 200)
            ));
        }
        transcript.push('\n');
    }
    let description =
        crate::util::text::one_line(&format!("Replay the workflow from session '{title}'"), 160);
    let mut body = String::from("## Recorded workflow\n\n");
    if !request.is_empty() {
        body.push_str(&format!(
            "Original request: {}\n\n",
            crate::util::text::one_line(&request, 400)
        ));
    }
    body.push_str("Steps:\n");
    if steps.is_empty() {
        body.push_str("1. Review the transcript in fixtures/transcript.md.\n");
    } else {
        body.push_str(&steps.join("\n"));
        body.push('\n');
    }
    body.push_str(
        "\n## Verification\n\nRe-run the commands from the transcript, then run the project's test command.\n",
    );
    let tools_field = if tools.is_empty() {
        String::new()
    } else {
        format!("allowed-tools: [{}]\n", tools.join(", "))
    };
    let skill = format!(
        "---\nversion: 2\ndescription: {description}\nwhen_to_use: repeating the workflow from this recorded session\ntriggers: []\nsuccess_criteria: [The workflow completes, The verification command passes]\nartifacts: []\n{tools_field}context: inline\n---\n\n{body}"
    );
    let tests =
        "[[test]]\nname = \"skill-body\"\ncommand = \"grep -q 'Recorded workflow' SKILL.md\"\n";
    let _ = name;
    (skill, tests.to_string(), transcript)
}

fn slug(value: &str) -> String {
    value
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|ch| if ch.is_alphanumeric() { ch } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ToolCall;

    #[test]
    fn generates_a_v2_skill_from_messages() {
        let messages = vec![
            Message::user("add a health endpoint"),
            Message::assistant(
                Some("working".to_string()),
                vec![ToolCall {
                    id: "1".to_string(),
                    name: "read_file".to_string(),
                    arguments: "{\"path\":\"src/main.rs\"}".to_string(),
                }],
            ),
        ];
        let (skill, tests, transcript) = generate("recorded", "Health endpoint", &messages);
        assert!(skill.starts_with("---\nversion: 2"));
        assert!(skill.contains("allowed-tools: [read_file]"));
        assert!(skill.contains("add a health endpoint"));
        assert!(tests.contains("Recorded workflow"));
        assert!(transcript.contains("read_file"));
        assert_eq!(slug("Health Endpoint!"), "health-endpoint");
    }
}
