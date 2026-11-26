//! `retrieve` tool: hybrid semantic + keyword code retrieval.

use super::{Tool, ToolContext, ToolOutput, schema_object};
use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::{Value, json};

pub struct Retrieve;

#[async_trait]
impl Tool for Retrieve {
    fn name(&self) -> &'static str {
        "retrieve"
    }

    fn description(&self) -> &'static str {
        "Find the most relevant code chunks for a question using the local semantic \
         index plus keyword search. Returns file:line snippets within a token budget."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "query": {"type": "string", "description": "Natural-language question or keywords."},
                "max_tokens": {
                    "type": "integer",
                    "minimum": 200,
                    "maximum": 6000,
                    "description": "Approximate snippet budget. Default 1200."
                }
            }),
            &["query"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    fn category(&self) -> super::ToolCategory {
        super::ToolCategory::Search
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .context("query is required")?
            .trim();
        if query.is_empty() {
            anyhow::bail!("query must not be empty");
        }
        let mut retrieval = ctx.retrieval.clone();
        if let Some(budget) = args.get("max_tokens").and_then(Value::as_u64) {
            retrieval.budget_tokens = (budget as usize).clamp(200, 6000);
        }
        let hits =
            crate::context::semantic::search(&ctx.cwd, &ctx.semantic, &retrieval, query).await?;
        if hits.is_empty() {
            return Ok(ToolOutput::text(
                "No matching code found. Try grep/glob or build the index with `palicode semantic index`.",
            ));
        }
        Ok(ToolOutput::text(crate::context::semantic::render_hits(
            &hits,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ToolsConfig;
    use tempfile::tempdir;

    #[tokio::test]
    async fn falls_back_to_keyword_search() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn authenticate() {}\n").unwrap();
        let ctx = ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        let output = Retrieve
            .execute(json!({"query": "authenticate"}), &ctx)
            .await
            .unwrap();
        assert!(output.content.contains("lib.rs:1"));
        assert!(output.content.contains("fn authenticate"));
    }
}
