//! Plan-mode tools.

use super::{Tool, ToolContext, ToolOutput, optional_str, schema_object};
use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};

/// Submit `.palicode/PLAN.md` for user review. The agent loop stops the turn
/// when this result is observed.
pub struct SubmitPlanTool;

#[async_trait]
impl Tool for SubmitPlanTool {
    fn name(&self) -> &'static str {
        "submit_plan"
    }

    fn description(&self) -> &'static str {
        "Submit the written plan for user review. Writes the plan to .palicode/PLAN.md \
         if a path is supplied, then stops the turn so the user can approve or request changes."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "path": {
                    "type": "string",
                    "description": "Plan file path, relative to the workspace. Defaults to .palicode/PLAN.md."
                },
                "summary": {
                    "type": "string",
                    "description": "Optional one-line summary shown in the review overlay."
                }
            }),
            &[],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let path = optional_str(&args, "path")
            .unwrap_or(".palicode/PLAN.md")
            .trim()
            .to_string();
        let resolved = ctx.resolve(&path)?;
        let content = std::fs::read_to_string(&resolved)
            .map_err(|err| anyhow::anyhow!("cannot read plan {}: {err}", resolved.display()))?;
        if content.trim().is_empty() {
            bail!("plan file {} is empty", resolved.display());
        }
        let summary = optional_str(&args, "summary")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("Plan ready for review");
        let mut output = ToolOutput::text(format!(
            "{summary}\n\nThe plan is ready for review ({} lines). \
             Approve it to switch to Build, or request changes with comments.",
            content.lines().count()
        ));
        output.metadata.plan_path = Some(path);
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ToolsConfig;
    use crate::tools::Tool;
    use serde_json::json;
    use tempfile::tempdir;

    #[tokio::test]
    async fn reads_the_plan_and_marks_it_for_review() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".palicode")).unwrap();
        std::fs::write(
            dir.path().join(".palicode/PLAN.md"),
            "# Plan\n\n1. Change the parser\n2. Run tests\n",
        )
        .unwrap();
        let ctx = ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        let output = SubmitPlanTool
            .execute(json!({"summary": "Parser plan"}), &ctx)
            .await
            .unwrap();
        assert!(output.content.contains("Parser plan"));
        assert_eq!(
            output.metadata.plan_path.as_deref(),
            Some(".palicode/PLAN.md")
        );
    }

    #[tokio::test]
    async fn rejects_an_empty_plan() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".palicode")).unwrap();
        std::fs::write(dir.path().join(".palicode/PLAN.md"), "   \n").unwrap();
        let ctx = ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        assert!(SubmitPlanTool.execute(json!({}), &ctx).await.is_err());
    }
}
