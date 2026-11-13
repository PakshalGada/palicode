//! Structured clarification: let the agent ask the user instead of guessing.

use super::{Tool, ToolContext, ToolOutput, optional_bool, required_str, schema_object};
use crate::approval::{QuestionAnswer, QuestionRequest};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};

pub struct AskUserTool;

const MAX_CHOICES: usize = 8;

#[async_trait]
impl Tool for AskUserTool {
    fn name(&self) -> &'static str {
        "ask_user"
    }

    fn description(&self) -> &'static str {
        "Ask the user a clarifying question and wait for their answer. Use when a request is \
         ambiguous, when options have materially different outcomes, or when destructive \
         actions lack explicit confirmation. Ask one focused question at a time and provide \
         concise suggested choices when possible. Do not overuse it for things you can decide."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "question": {"type": "string", "description": "A single, focused question for the user."},
                "choices": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Optional suggested answers (max 8). The user may also reply with free text."
                },
                "allow_free_text": {
                    "type": "boolean",
                    "description": "Whether the user may type a custom answer instead of a choice. Default true."
                }
            }),
            &["question"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let question = required_str(&args, "question")?.to_string();
        if question.trim().is_empty() {
            anyhow::bail!("question must not be empty");
        }
        let mut choices: Vec<String> = Vec::new();
        if let Some(Value::Array(items)) = args.get("choices") {
            for item in items.iter().take(MAX_CHOICES) {
                let text = item
                    .as_str()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| anyhow::anyhow!("choices entries must be non-empty strings"))?;
                choices.push(text);
            }
            if items.len() > MAX_CHOICES {
                anyhow::bail!("at most {MAX_CHOICES} choices are supported");
            }
        }
        let allow_free_text = optional_bool(&args, "allow_free_text", true)?;

        let Some(asker) = ctx.asker.clone() else {
            return Ok(ToolOutput::text(
                "No interactive user is attached to this session, so the question could not be \
                 delivered (headless run). Proceed with your best judgment and state the \
                 assumption you would have asked about.",
            ));
        };

        let request = QuestionRequest {
            question,
            choices,
            allow_free_text,
        };
        match asker.ask(&request).await {
            Ok(QuestionAnswer::Choice(choice)) => {
                Ok(ToolOutput::text(format!("The user selected: {choice}")))
            }
            Ok(QuestionAnswer::Text(text)) => {
                Ok(ToolOutput::text(format!("The user replied: {text}")))
            }
            Ok(QuestionAnswer::Skipped) => Ok(ToolOutput::text(
                "The user dismissed the question without answering. Proceed with your best \
                 judgment and state the assumption.",
            )),
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::Asker;
    use async_trait::async_trait;
    use std::sync::Arc;

    struct FakeAsker;

    #[async_trait]
    impl Asker for FakeAsker {
        async fn ask(&self, _request: &QuestionRequest) -> Result<QuestionAnswer> {
            Ok(QuestionAnswer::Choice("option B".to_string()))
        }
    }

    fn context_with_asker(asker: Option<Arc<dyn Asker>>) -> ToolContext {
        let mut ctx = super::super::ToolContext::from_config(
            std::path::Path::new("/tmp/opencode"),
            &crate::config::ToolsConfig::default(),
        )
        .unwrap();
        ctx.asker = asker;
        ctx
    }

    #[tokio::test]
    async fn forwards_question_and_reports_choice() {
        std::fs::create_dir_all("/tmp/opencode/ask").unwrap();
        let mut ctx = context_with_asker(Some(Arc::new(FakeAsker)));
        ctx.cwd = std::path::PathBuf::from("/tmp/opencode/ask");
        ctx.asker = Some(Arc::new(FakeAsker));
        let output = AskUserTool
            .execute(
                json!({"question": "Which database?", "choices": ["Postgres", "SQLite"]}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            output.content.contains("option B"),
            "got: {}",
            output.content
        );
    }

    #[tokio::test]
    async fn headless_session_reports_no_user() {
        std::fs::create_dir_all("/tmp/opencode").unwrap();
        let ctx = context_with_asker(None);
        let output = AskUserTool
            .execute(json!({"question": "Proceed?"}), &ctx)
            .await
            .unwrap();
        assert!(
            output.content.contains("No interactive user"),
            "got: {}",
            output.content
        );
    }
}
