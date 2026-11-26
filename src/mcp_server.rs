//! palicode as an MCP server over stdio.
//!
//! Exposes the tool registry to MCP clients. Read-only tools are exposed by
//! default; mutating tools require `--full`. The server trusts the process that
//! launched it, but still applies the workspace path sandbox.

use crate::config::Config;
use crate::tools::{ToolContext, ToolRegistry};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const PROTOCOL_VERSION: &str = "2024-11-05";

pub async fn serve(config: &Config, ctx: &ToolContext, full: bool) -> Result<()> {
    let registry = registry_for(config, ctx, full);
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = stdin.next_line().await? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(line) {
            Ok(request) => request,
            Err(err) => {
                let response = error_response(Value::Null, -32700, &format!("parse error: {err}"));
                write_response(&mut stdout, &response).await?;
                continue;
            }
        };
        if let Some(response) = handle_request(&request, &registry, ctx).await {
            write_response(&mut stdout, &response).await?;
        }
    }
    Ok(())
}

fn registry_for(config: &Config, ctx: &ToolContext, full: bool) -> ToolRegistry {
    let base = ToolRegistry::for_config_at(config, &ctx.cwd);
    if full {
        return base;
    }
    let allowed: Vec<String> = base
        .names()
        .into_iter()
        .filter(|name| base.get(name).map(|tool| tool.read_only()).unwrap_or(false))
        .map(str::to_string)
        .collect();
    base.subset(&allowed)
}

async fn handle_request(
    request: &Value,
    registry: &ToolRegistry,
    ctx: &ToolContext,
) -> Option<Value> {
    let id = request.get("id").cloned();
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
    let respond = |result: Value| id.as_ref().map(|id| success_response(id.clone(), result));
    match method {
        "initialize" => respond(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {"tools": {"listChanged": false}, "resources": {}},
            "serverInfo": {"name": "palicode", "version": env!("CARGO_PKG_VERSION")}
        })),
        "notifications/initialized" | "notifications/cancelled" => None,
        "ping" => respond(json!({})),
        "tools/list" => respond(json!({
            "tools": registry.specs().iter().map(|spec| json!({
                "name": spec.function.name,
                "description": spec.function.description,
                "inputSchema": spec.function.parameters,
            })).collect::<Vec<_>>()
        })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = if registry.get(name).is_none() {
                Err(format!("unknown or unavailable tool '{name}'"))
            } else {
                registry
                    .execute(name, arguments, ctx)
                    .await
                    .map_err(|err| format!("{err:#}"))
            };
            let response = match result {
                Ok(output) => {
                    let mut text = output.content;
                    if let Some(diff) = output.diff {
                        text.push_str("\n\n```diff\n");
                        text.push_str(&diff);
                        text.push_str("\n```");
                    }
                    json!({"content": [{"type": "text", "text": text}], "isError": false})
                }
                Err(err) => json!({"content": [{"type": "text", "text": err}], "isError": true}),
            };
            respond(response)
        }
        "resources/list" => respond(json!({"resources": []})),
        "prompts/list" => respond(json!({"prompts": []})),
        other => id
            .as_ref()
            .map(|id| error_response(id.clone(), -32601, &format!("unknown method '{other}'"))),
    }
}

fn success_response(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

async fn write_response(stdout: &mut tokio::io::Stdout, response: &Value) -> Result<()> {
    let line = serde_json::to_string(response).context("cannot encode MCP response")?;
    stdout.write_all(line.as_bytes()).await?;
    stdout.write_all(b"\n").await?;
    stdout.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ToolsConfig;
    use tempfile::tempdir;

    async fn call(request: Value, registry: &ToolRegistry, ctx: &ToolContext) -> Option<Value> {
        handle_request(&request, registry, ctx).await
    }

    #[tokio::test]
    async fn advertises_read_only_tools_by_default() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let config = Config::default();
        let ctx = ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        let registry = registry_for(&config, &ctx, false);
        let response = call(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            &registry,
            &ctx,
        )
        .await
        .unwrap();
        let tools = response["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|tool| tool["name"] == "read_file"));
        assert!(!tools.iter().any(|tool| tool["name"] == "write_file"));

        let response = call(
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "read_file", "arguments": {"path": "a.txt"}}
            }),
            &registry,
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(response["result"]["isError"], false);
        assert!(
            response["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("hello")
        );
    }

    #[tokio::test]
    async fn full_mode_allows_mutations() {
        let dir = tempdir().unwrap();
        let config = Config::default();
        let ctx = ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        let registry = registry_for(&config, &ctx, true);
        assert!(registry.get("write_file").is_some());
    }

    #[tokio::test]
    async fn handles_initialize_and_ping() {
        let dir = tempdir().unwrap();
        let config = Config::default();
        let ctx = ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        let registry = registry_for(&config, &ctx, false);
        let response = call(
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
            &registry,
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(response["result"]["serverInfo"]["name"], "palicode");
        let response = call(
            json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
            &registry,
            &ctx,
        )
        .await
        .unwrap();
        assert!(response["result"].is_object());
    }
}
