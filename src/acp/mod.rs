//! Agent Client Protocol (ACP) adapter over stdio.
//!
//! Implements the JSON-RPC surface used by editors such as Zed:
//! `initialize`, `session/new`, `session/prompt`, and `session/update`
//! notifications, plus `session/cancel`.
//!
//! The protocol is newline-delimited JSON-RPC 2.0, with responses and
//! notifications written to stdout. Use `palicode acp` to start it.

use crate::agent::{AgentEvent, AgentSession};
use crate::config::Config;
use crate::provider::{self, Provider};
use crate::tools::{ToolContext, ToolRegistry};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::mpsc;

const PROTOCOL_VERSION: u64 = 1;

/// Resolve the provider and serve ACP over the process stdin/stdout.
pub async fn run(
    config: Config,
    ctx: ToolContext,
    provider_name: Option<String>,
    model: Option<String>,
) -> Result<()> {
    let resolved = provider::resolve(&config, provider_name.as_deref(), model.as_deref()).await?;
    serve(
        config,
        ctx,
        resolved.provider,
        resolved.model,
        tokio::io::stdin(),
        tokio::io::stdout(),
    )
    .await
}

/// Serve ACP on arbitrary streams (used by tests and embedders).
pub async fn serve<R, W>(
    config: Config,
    base_ctx: ToolContext,
    provider: Arc<dyn Provider>,
    model: String,
    input: R,
    output: W,
) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut writer = BufWriter::new(output);
        while let Some(value) = out_rx.recv().await {
            let line = serde_json::to_vec(&value).context("cannot encode ACP message")?;
            writer.write_all(&line).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
        }
        writer.flush().await?;
        Ok::<(), anyhow::Error>(())
    });

    let mut lines = BufReader::new(input).lines();
    let mut sessions: HashMap<String, AgentSession> = HashMap::new();
    let mut cancel_tokens: HashMap<String, Arc<AtomicBool>> = HashMap::new();

    while let Some(line) = lines.next_line().await? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(line) {
            Ok(message) => message,
            Err(err) => {
                let _ = out_tx.send(error_response(
                    Value::Null,
                    -32700,
                    &format!("invalid JSON: {err}"),
                ));
                continue;
            }
        };
        let id = message.get("id").cloned();
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let params = message.get("params").cloned().unwrap_or(Value::Null);

        // Notifications have no id.
        if id.is_none() {
            if method == "session/cancel" {
                let session_id = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(token) = cancel_tokens.get(session_id) {
                    token.store(true, Ordering::SeqCst);
                }
            }
            continue;
        }
        let id = id.unwrap_or(Value::Null);

        match method.as_str() {
            "initialize" => {
                let _ = out_tx.send(success_response(
                    id,
                    json!({
                        "protocolVersion": PROTOCOL_VERSION,
                        "agentCapabilities": {
                            "promptCapabilities": {
                                "image": false,
                                "audio": false,
                                "embeddedContext": false
                            },
                            "loadSession": false
                        },
                        "agentInfo": {
                            "name": "palicode",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "authMethods": []
                    }),
                ));
            }
            "authenticate" => {
                let _ = out_tx.send(success_response(id, json!({})));
            }
            "session/new" => {
                let cwd = params
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| base_ctx.cwd.clone());
                let ctx = match ToolContext::from_config_full(
                    &cwd,
                    &config.tools,
                    &config.web,
                    &config.lsp,
                    &config.sandbox,
                    &config.mcp,
                    config.project_trusted,
                ) {
                    Ok(ctx) => ctx,
                    Err(err) => {
                        let _ = out_tx.send(error_response(id, -32602, &format!("{err:#}")));
                        continue;
                    }
                };
                let session_id = uuid::Uuid::new_v4().to_string();
                let mut session = AgentSession::new(
                    provider.clone(),
                    model.clone(),
                    ToolRegistry::for_config_at(&config, &ctx.cwd),
                    ctx,
                    &config,
                );
                session.set_session_id(session_id.clone());
                sessions.insert(session_id.clone(), session);
                cancel_tokens.insert(session_id.clone(), Arc::new(AtomicBool::new(false)));
                let _ = out_tx.send(success_response(id, json!({"sessionId": session_id})));
            }
            "session/prompt" => {
                let session_id = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let Some(session) = sessions.get_mut(&session_id) else {
                    let _ = out_tx.send(error_response(id, -32602, "unknown session"));
                    continue;
                };
                let prompt = prompt_text(&params);
                if prompt.trim().is_empty() {
                    let _ = out_tx.send(error_response(id, -32602, "empty prompt"));
                    continue;
                }
                let token = cancel_tokens
                    .entry(session_id.clone())
                    .or_insert_with(|| Arc::new(AtomicBool::new(false)))
                    .clone();
                token.store(false, Ordering::SeqCst);
                session.set_interrupt_token(token.clone());

                let tx = out_tx.clone();
                let sid = session_id.clone();
                let mut sink = move |event: AgentEvent| {
                    if let Some(update) = update_notification(&sid, &event) {
                        let _ = tx.send(update);
                    }
                };
                let result = session.run_turn(&prompt, &mut sink).await;
                match result {
                    Ok(_) => {
                        let stop_reason = if token.load(Ordering::SeqCst) {
                            "cancelled"
                        } else {
                            "end_turn"
                        };
                        let _ =
                            out_tx.send(success_response(id, json!({"stopReason": stop_reason})));
                    }
                    Err(err) => {
                        let _ = out_tx.send(error_response(id, -32603, &format!("{err:#}")));
                    }
                }
            }
            "session/agents" => {
                let registry =
                    crate::agents::AgentRegistry::load(&base_ctx.cwd, config.project_trusted);
                let agents: Vec<Value> = registry
                    .primary_agents()
                    .into_iter()
                    .chain(registry.subagents())
                    .map(|agent| {
                        json!({
                            "name": agent.name,
                            "mode": agent.mode.label(),
                            "description": agent.description,
                        })
                    })
                    .collect();
                let _ = out_tx.send(success_response(id, json!({"agents": agents})));
            }
            "session/set_agent" => {
                let session_id = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let agent = params
                    .get("agent")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let Some(session) = sessions.get_mut(session_id) else {
                    let _ = out_tx.send(error_response(id, -32602, "unknown session"));
                    continue;
                };
                match session.set_primary_agent_by_name(agent) {
                    Ok(()) => {
                        let _ = out_tx.send(success_response(
                            id,
                            json!({
                                "agent": session.active_agent().unwrap_or("build"),
                                "model": session.model(),
                                "mode": session.approval_mode().as_str(),
                            }),
                        ));
                    }
                    Err(err) => {
                        let _ = out_tx.send(error_response(id, -32602, &format!("{err:#}")));
                    }
                }
            }
            "session/load" => {
                let _ = out_tx.send(error_response(id, -32601, "session/load is not supported"));
            }
            other => {
                let _ = out_tx.send(error_response(
                    id,
                    -32601,
                    &format!("unknown method '{other}'"),
                ));
            }
        }
    }

    drop(out_tx);
    writer.await.context("ACP writer task failed")??;
    Ok(())
}

fn prompt_text(params: &Value) -> String {
    let Some(items) = params.get("prompt").and_then(Value::as_array) else {
        return String::new();
    };
    let mut text = Vec::new();
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(value) = item.get("text").and_then(Value::as_str) {
                    text.push(value.to_string());
                }
            }
            Some("resource_link") => {
                if let Some(uri) = item.get("uri").and_then(Value::as_str) {
                    text.push(format!("[{uri}]"));
                }
            }
            _ => {}
        }
    }
    text.join("\n")
}

fn success_response(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message}
    })
}

fn update_notification(session_id: &str, event: &AgentEvent) -> Option<Value> {
    let update = match event {
        AgentEvent::TextDelta(text) => json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": text}
        }),
        AgentEvent::ReasoningDelta(text) => json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": {"type": "text", "text": text}
        }),
        AgentEvent::ToolCall {
            id,
            name,
            arguments,
        } => json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "title": name,
            "kind": "other",
            "status": "pending",
            "rawInput": serde_json::from_str::<Value>(arguments)
                .unwrap_or_else(|_| Value::String(arguments.clone()))
        }),
        AgentEvent::ToolResult {
            id,
            name,
            output,
            is_error,
            ..
        } => json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "title": name,
            "status": if *is_error { "failed" } else { "completed" },
            "rawOutput": output
        }),
        AgentEvent::Status(text) if !text.trim().is_empty() => json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": format!("{text}\n")}
        }),
        _ => return None,
    };
    Some(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": session_id, "update": update}
    }))
}

/// Validate that a session exists; used by embedders/tests.
pub fn session_exists(sessions: &HashMap<String, AgentSession>, id: &str) -> bool {
    sessions.contains_key(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ToolsConfig;
    use crate::provider::types::ProviderStream;
    use crate::provider::{ChatRequest, ChatResponse, StreamEvent};
    use async_trait::async_trait;
    use std::time::Duration;
    use tempfile::tempdir;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};

    struct EchoProvider;

    #[async_trait]
    impl Provider for EchoProvider {
        fn name(&self) -> &str {
            "mock"
        }
        fn base_url(&self) -> &str {
            "http://localhost"
        }
        async fn chat_stream(&self, _request: ChatRequest) -> Result<ProviderStream> {
            let (tx, stream) = ProviderStream::channel(4);
            tx.send(Ok(StreamEvent::TextDelta("ACP ".to_string())))
                .await
                .unwrap();
            tx.send(Ok(StreamEvent::TextDelta("answer".to_string())))
                .await
                .unwrap();
            tx.send(Ok(StreamEvent::Finished(ChatResponse {
                content: "ACP answer".to_string(),
                ..ChatResponse::default()
            })))
            .await
            .unwrap();
            Ok(stream)
        }
        async fn list_models(&self) -> Result<Vec<String>> {
            Ok(vec!["mock".to_string()])
        }
    }

    async fn read_message(reader: &mut BufReader<tokio::io::DuplexStream>) -> Value {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("timed out waiting for ACP line")
            .unwrap();
        serde_json::from_str(line.trim()).expect("invalid ACP JSON")
    }

    #[tokio::test]
    async fn serves_initialize_new_and_prompt_with_updates() {
        let dir = tempdir().unwrap();
        let config = Config::default();
        let ctx = ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        let (client_in, server_in) = duplex(64 * 1024);
        let (server_out, client_out) = duplex(64 * 1024);
        let task = tokio::spawn(serve(
            config,
            ctx,
            Arc::new(EchoProvider),
            "mock".to_string(),
            server_in,
            server_out,
        ));

        let mut writer = client_in;
        let mut reader = BufReader::new(client_out);

        writer
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n")
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let initialized = read_message(&mut reader).await;
        assert_eq!(initialized["result"]["protocolVersion"], 1);
        assert_eq!(initialized["result"]["agentInfo"]["name"], "palicode");

        let new_session = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": {"cwd": dir.path().display().to_string()}
        });
        writer
            .write_all(format!("{new_session}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let created = read_message(&mut reader).await;
        let session_id = created["result"]["sessionId"].as_str().unwrap().to_string();

        let prompt = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {"sessionId": session_id, "prompt": [{"type": "text", "text": "hi"}]}
        });
        writer
            .write_all(format!("{prompt}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();

        let mut saw_update = false;
        let response = loop {
            let message = read_message(&mut reader).await;
            if message.get("method").and_then(Value::as_str) == Some("session/update") {
                saw_update = true;
                let text = message["params"]["update"]["content"]["text"]
                    .as_str()
                    .unwrap_or("");
                assert!(text.contains("ACP") || text.contains("answer"));
                continue;
            }
            break message;
        };
        assert!(saw_update);
        assert_eq!(response["id"], 3);
        assert_eq!(response["result"]["stopReason"], "end_turn");

        drop(writer);
        task.await.unwrap().unwrap();
    }
}
