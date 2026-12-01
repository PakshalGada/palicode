//! Batch tool: run several read-only tool calls in one model turn.
//!
//! Mutating tools are deliberately rejected here. They still go through the
//! normal one-call-at-a-time permission path, which keeps batch execution
//! simple and safe.

use super::{Tool, ToolContext, ToolOutput, schema_object};
use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};

pub struct BatchTool;

#[async_trait]
impl Tool for BatchTool {
    fn name(&self) -> &'static str {
        "batch"
    }

    fn description(&self) -> &'static str {
        "Run up to 20 read-only tools in one call. Use this to inspect several files or \
         searches without filling the context with separate tool results. Mutating tools \
         and nested batch/task calls are rejected."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "calls": {
                    "type": "array",
                    "maxItems": 20,
                    "items": {
                        "type": "object",
                        "properties": {
                            "tool": {"type": "string"},
                            "args": {"type": "object"}
                        },
                        "required": ["tool"]
                    }
                },
                "parallel": {"type": "boolean", "description": "Run read-only calls concurrently. Default true."},
                "max_concurrency": {"type": "integer", "description": "Maximum parallel calls (default 4, max 8)."}
            }),
            &["calls"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        bail!("batch is executed by the tool registry")
    }
}
