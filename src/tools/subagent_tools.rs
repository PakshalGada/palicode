//! Tools for inspecting and steering live subagents.

use super::task::Delivery;
use super::{Tool, ToolContext, ToolOutput, required_str, schema_object};
use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::time::Duration;

fn runner(ctx: &ToolContext) -> Result<&std::sync::Arc<dyn super::task::SubagentRunner>> {
    ctx.subagent
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("subagents are not available in this context"))
}

pub struct ListSubagentsTool;

#[async_trait]
impl Tool for ListSubagentsTool {
    fn name(&self) -> &'static str {
        "list_subagents"
    }

    fn description(&self) -> &'static str {
        "List live and recently finished subagents with their ids, status, model, and worktree."
    }

    fn schema(&self) -> Value {
        schema_object(json!({}), &[])
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let infos = runner(ctx)?.list();
        if infos.is_empty() {
            return Ok(ToolOutput::text("No subagents have been started."));
        }
        Ok(ToolOutput::text(serde_json::to_string_pretty(&infos)?))
    }
}

pub struct SendSubagentMessageTool;

#[async_trait]
impl Tool for SendSubagentMessageTool {
    fn name(&self) -> &'static str {
        "send_subagent_message"
    }

    fn description(&self) -> &'static str {
        "Send a message to a running subagent. delivery=steer joins at the next safe point, \
         queue waits for the current turn, interject interrupts immediately."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "id": {"type": "string", "description": "Subagent id from list_subagents."},
                "message": {"type": "string", "description": "Message or new instruction."},
                "delivery": {
                    "type": "string",
                    "enum": ["steer", "queue", "interject"],
                    "description": "Delivery mode. Defaults to steer."
                }
            }),
            &["id", "message"],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let id = required_str(&args, "id")?;
        let message = required_str(&args, "message")?;
        if message.trim().is_empty() {
            bail!("message must not be empty");
        }
        let delivery = args
            .get("delivery")
            .and_then(Value::as_str)
            .and_then(Delivery::parse)
            .unwrap_or(Delivery::Steer);
        runner(ctx)?.send(id, message, delivery)?;
        Ok(ToolOutput::text(format!(
            "Sent message to subagent '{id}' ({delivery:?})."
        )))
    }
}

pub struct WaitSubagentTool;

#[async_trait]
impl Tool for WaitSubagentTool {
    fn name(&self) -> &'static str {
        "wait_subagent"
    }

    fn description(&self) -> &'static str {
        "Wait for a subagent to finish and return its final report, or report that it is still running."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "id": {"type": "string", "description": "Subagent id."},
                "timeout_ms": {"type": "integer", "description": "Maximum wait in milliseconds (default 30000)."}
            }),
            &["id"],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let id = required_str(&args, "id")?;
        let timeout = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(30_000)
            .min(600_000);
        match runner(ctx)?.wait(id, Duration::from_millis(timeout)).await {
            Ok(output) => Ok(ToolOutput::text(format!(
                "Subagent '{id}' finished:\n{}",
                output.summary
            ))),
            Err(err) => Ok(ToolOutput::text(format!(
                "Subagent '{id}' is not ready: {err:#}"
            ))),
        }
    }
}

pub struct KillSubagentTool;

#[async_trait]
impl Tool for KillSubagentTool {
    fn name(&self) -> &'static str {
        "kill_subagent"
    }

    fn description(&self) -> &'static str {
        "Stop a running subagent. Its partial transcript is preserved."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({"id": {"type": "string", "description": "Subagent id."}}),
            &["id"],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let id = required_str(&args, "id")?;
        runner(ctx)?.stop(id)?;
        Ok(ToolOutput::text(format!("Stopping subagent '{id}'.")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::task::{SubagentInfo, SubagentOutput, SubagentRunner};
    use crate::tools::{Tool, ToolContext};
    use async_trait::async_trait;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Fake {
        sent: Mutex<Vec<(String, String, Delivery)>>,
        stopped: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl SubagentRunner for Fake {
        async fn run(
            &self,
            _request: super::super::task::SubagentRequest,
        ) -> Result<SubagentOutput> {
            Ok(SubagentOutput::default())
        }

        fn list(&self) -> Vec<SubagentInfo> {
            vec![SubagentInfo {
                id: "agent-1".to_string(),
                description: "research".to_string(),
                status: "running".to_string(),
                ..SubagentInfo::default()
            }]
        }

        fn send(&self, id: &str, message: &str, delivery: Delivery) -> Result<()> {
            self.sent
                .lock()
                .unwrap()
                .push((id.to_string(), message.to_string(), delivery));
            Ok(())
        }

        fn stop(&self, id: &str) -> Result<()> {
            self.stopped.lock().unwrap().push(id.to_string());
            Ok(())
        }

        async fn wait(&self, id: &str, _timeout: std::time::Duration) -> Result<SubagentOutput> {
            Ok(SubagentOutput {
                id: id.to_string(),
                summary: "done".to_string(),
                ..SubagentOutput::default()
            })
        }
    }

    fn ctx(runner: Arc<Fake>) -> ToolContext {
        let mut ctx = ToolContext::from_config(
            std::path::Path::new("/tmp"),
            &crate::config::ToolsConfig::default(),
        )
        .unwrap();
        ctx.subagent = Some(runner);
        ctx
    }

    #[tokio::test]
    async fn lists_and_messages_a_subagent() {
        let runner = Arc::new(Fake::default());
        let ctx = ctx(Arc::clone(&runner));
        let list = ListSubagentsTool.execute(json!({}), &ctx).await.unwrap();
        assert!(list.content.contains("agent-1"));
        SendSubagentMessageTool
            .execute(
                json!({"id": "agent-1", "message": "check tests", "delivery": "queue"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(runner.sent.lock().unwrap()[0].2, Delivery::Queue);
        KillSubagentTool
            .execute(json!({"id": "agent-1"}), &ctx)
            .await
            .unwrap();
        assert_eq!(runner.stopped.lock().unwrap()[0], "agent-1");
    }
}
