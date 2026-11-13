//! Native Anthropic Messages API provider (streaming, tools, images, thinking).

use super::openai::SseDecoder;
use super::types::{
    ChatRequest, ChatResponse, Message, Provider, ProviderStream, Role, StreamEvent, ToolCall,
    Usage,
};
use crate::config::ProviderConfig;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, warn};

const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u32 = 8192;
const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
const MODELS_TIMEOUT: Duration = Duration::from_secs(20);

pub struct Anthropic {
    name: String,
    base_url: String,
    chat_url: String,
    models_url: String,
    api_key: Option<String>,
    client: reqwest::Client,
    max_tokens: u32,
}

impl Anthropic {
    pub fn new(config: &ProviderConfig, client: reqwest::Client) -> Result<Self> {
        if config.base_url.trim().is_empty() {
            bail!("provider '{}' has no base_url", config.name);
        }
        let root = config.base_url.trim_end_matches('/');
        let has_v1 = root.ends_with("/v1");
        let chat_url = if root.ends_with("/messages") {
            root.to_string()
        } else if has_v1 {
            format!("{root}/messages")
        } else {
            format!("{root}/v1/messages")
        };
        let models_url = config
            .models_url
            .as_ref()
            .filter(|url| !url.trim().is_empty())
            .map(|url| url.trim().to_string())
            .unwrap_or_else(|| {
                if has_v1 {
                    format!("{root}/models")
                } else {
                    format!("{root}/v1/models")
                }
            });
        Ok(Self {
            name: config.name.clone(),
            base_url: config.base_url.clone(),
            chat_url,
            models_url,
            api_key: config.api_key(),
            client,
            max_tokens: DEFAULT_MAX_TOKENS,
        })
    }

    fn auth(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let request = request.header("anthropic-version", ANTHROPIC_VERSION);
        match &self.api_key {
            Some(key) => request.header("x-api-key", key),
            None => request,
        }
    }

    /// Build the Messages API request body.
    ///
    /// Prompt caching uses up to three of Anthropic's four breakpoints: the
    /// system prompt, the final tool definition, and the final message block.
    /// Keeping the layout stable makes the cached prefix reusable across turns.
    fn build_body(&self, request: &ChatRequest) -> Value {
        let (system, mut messages) = build_messages(&request.messages);
        if request.prompt_cache {
            mark_last_message_cache(&mut messages);
        }
        let mut body = json!({
            "model": request.model.clone(),
            "max_tokens": request.max_tokens.unwrap_or(self.max_tokens),
            "stream": true,
            "messages": messages,
        });
        if let Some(system) = system {
            if request.prompt_cache {
                body["system"] = json!([{
                    "type": "text",
                    "text": system,
                    "cache_control": {"type": "ephemeral"},
                }]);
            } else {
                body["system"] = Value::String(system);
            }
        }
        // Current Anthropic models reject temperature/top_p/top_k (HTTP 400),
        // so reasoning effort and prompt caching are the supported controls.
        if !request.tools.is_empty() {
            let mut tools: Vec<Value> = request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.function.name,
                        "description": tool.function.description,
                        "input_schema": tool.function.parameters,
                    })
                })
                .collect();
            if request.prompt_cache
                && let Some(last) = tools.last_mut()
            {
                last["cache_control"] = json!({"type": "ephemeral"});
            }
            body["tools"] = Value::Array(tools);
        }
        if let Some(effort) = request
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|effort| !effort.is_empty())
        {
            body["output_config"] = json!({"effort": effort});
            body["thinking"] = json!({"type": "adaptive", "display": "summarized"});
        }
        body
    }

    async fn send_with_retry(
        &self,
        build: impl Fn() -> reqwest::RequestBuilder,
        label: &str,
    ) -> Result<reqwest::Response> {
        let mut last_error = None;
        for attempt in 0..3usize {
            let response = build()
                .timeout(REQUEST_TIMEOUT)
                .send()
                .await
                .with_context(|| format!("{label} request to '{}' failed", self.name))?;
            let status = response.status();
            if status.is_success() {
                return Ok(response);
            }
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok());
            let body = response.text().await.unwrap_or_default();
            if status.as_u16() == 429 || status.is_server_error() {
                let wait = retry_after
                    .map(Duration::from_secs)
                    .unwrap_or_else(|| Duration::from_secs(2_u64.saturating_pow(attempt as u32)))
                    .min(MAX_RETRY_WAIT);
                warn!(
                    provider = %self.name,
                    status = status.as_u16(),
                    attempt,
                    "anthropic rate limited or unavailable; retrying"
                );
                last_error = Some(format!(
                    "{label} failed with {status}: {}",
                    body.trim().chars().take(500).collect::<String>()
                ));
                tokio::time::sleep(wait).await;
                continue;
            }
            let hint = if status.as_u16() == 401 || status.as_u16() == 403 {
                "\nhint: check the Anthropic API key (ANTHROPIC_API_KEY or credentials.toml)."
            } else {
                ""
            };
            bail!(
                "{label} failed with {status}: {}{hint}",
                body.trim().chars().take(1_000).collect::<String>()
            );
        }
        bail!(
            "{}",
            last_error.unwrap_or_else(|| format!("{label} failed after retries"))
        )
    }
}

#[async_trait]
impl Provider for Anthropic {
    fn name(&self) -> &str {
        &self.name
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn chat_stream(&self, request: ChatRequest) -> Result<ProviderStream> {
        let body = self.build_body(&request);

        debug!(
            provider = %self.name,
            model = %request.model,
            messages = request.messages.len(),
            "starting anthropic stream"
        );

        let response = self
            .send_with_retry(
                || self.auth(self.client.post(&self.chat_url)).json(&body),
                "anthropic chat request",
            )
            .await?;

        let mut byte_stream = response.bytes_stream();
        let (tx, stream) = ProviderStream::channel(256);
        let provider_name = self.name.clone();
        tokio::spawn(async move {
            let mut decoder = SseDecoder::default();
            let mut state = AnthropicStreamState::default();
            while let Some(chunk) = byte_stream.next().await {
                let chunk = match chunk {
                    Ok(chunk) => chunk,
                    Err(err) => {
                        let _ = tx
                            .send(Err(anyhow::anyhow!(
                                "anthropic stream error from '{provider_name}': {err}"
                            )))
                            .await;
                        return;
                    }
                };
                for data in decoder.push(&chunk) {
                    if !pump(&mut state, &data, &tx).await {
                        return;
                    }
                }
                if state.finished {
                    return;
                }
            }
            for data in decoder.finish() {
                if !pump(&mut state, &data, &tx).await {
                    return;
                }
                if state.finished {
                    return;
                }
            }
            if !state.finished {
                let _ = tx
                    .send(Err(anyhow::anyhow!(
                        "anthropic stream from '{provider_name}' ended without message_stop"
                    )))
                    .await;
            }
        });

        Ok(stream)
    }

    async fn list_models(&self) -> Result<Vec<String>> {
        let response = self
            .send_with_retry(
                || {
                    self.auth(self.client.get(&self.models_url))
                        .timeout(MODELS_TIMEOUT)
                },
                "anthropic model list",
            )
            .await?;
        let value: Value = response
            .json()
            .await
            .with_context(|| format!("invalid model list JSON from '{}'", self.name))?;
        let models = value
            .get("data")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("id").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if models.is_empty() {
            warn!(provider = %self.name, "anthropic advertised zero models");
        }
        Ok(models)
    }
}

/// Convert internal OpenAI-shaped messages into Anthropic `(system, messages)`.
fn build_messages(messages: &[Message]) -> (Option<String>, Vec<Value>) {
    let mut system = Vec::new();
    let mut out: Vec<Value> = Vec::new();
    let mut last_was_tool_result = false;

    for message in messages {
        match message.role {
            Role::System => {
                if let Some(content) = message.content.as_deref()
                    && !content.trim().is_empty()
                {
                    system.push(content.to_string());
                }
            }
            Role::User => {
                let mut blocks = Vec::new();
                if let Some(content) = message.content.as_deref()
                    && !content.is_empty()
                {
                    blocks.push(json!({"type": "text", "text": content}));
                }
                for image in &message.images {
                    blocks.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": image.mime,
                            "data": image.data_base64,
                        }
                    }));
                }
                if blocks.is_empty() {
                    blocks.push(json!({"type": "text", "text": ""}));
                }
                out.push(json!({"role": "user", "content": blocks}));
                last_was_tool_result = false;
            }
            Role::Assistant => {
                let mut blocks = Vec::new();
                if let Some(content) = message.content.as_deref()
                    && !content.is_empty()
                {
                    blocks.push(json!({"type": "text", "text": content}));
                }
                for call in &message.tool_calls {
                    let input: Value =
                        serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": input,
                    }));
                }
                if blocks.is_empty() {
                    blocks.push(json!({"type": "text", "text": ""}));
                }
                out.push(json!({"role": "assistant", "content": blocks}));
                last_was_tool_result = false;
            }
            Role::Tool => {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": message.tool_call_id.clone().unwrap_or_default(),
                    "content": message.content.clone().unwrap_or_default(),
                });
                if last_was_tool_result
                    && let Some(last) = out.last_mut()
                    && let Some(blocks) = last.get_mut("content").and_then(Value::as_array_mut)
                {
                    blocks.push(block);
                } else {
                    out.push(json!({"role": "user", "content": [block]}));
                    last_was_tool_result = true;
                }
            }
        }
    }

    let system = (!system.is_empty()).then(|| system.join("\n\n"));
    (system, out)
}

fn mark_last_message_cache(messages: &mut [Value]) {
    if let Some(last) = messages.last_mut()
        && let Some(blocks) = last.get_mut("content").and_then(Value::as_array_mut)
        && let Some(block) = blocks.last_mut()
    {
        block["cache_control"] = json!({"type": "ephemeral"});
    }
}

#[derive(Debug, Default)]
struct ToolAccumulator {
    index: u64,
    id: String,
    name: String,
    input: String,
}

#[derive(Debug, Default)]
struct AnthropicStreamState {
    content: String,
    reasoning: String,
    tools: Vec<ToolAccumulator>,
    usage: Usage,
    finish_reason: Option<String>,
    finished: bool,
}

impl AnthropicStreamState {
    fn ingest(&mut self, data: &str) -> Result<Vec<StreamEvent>> {
        let value: Value =
            serde_json::from_str(data).context("invalid streaming JSON from anthropic")?;
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut events = Vec::new();
        match kind {
            "message_start" => {
                if let Some(usage) = value.pointer("/message/usage") {
                    self.usage.prompt_tokens = usage
                        .get("input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    self.usage.cache_read_tokens = usage
                        .get("cache_read_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    self.usage.cache_write_tokens = usage
                        .get("cache_creation_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                }
            }
            "content_block_start" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                let block = value.get("content_block").cloned().unwrap_or(Value::Null);
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    self.tools.push(ToolAccumulator {
                        index,
                        id: block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        name: block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        input: String::new(),
                    });
                }
            }
            "content_block_delta" => {
                let delta = value.get("delta").cloned().unwrap_or(Value::Null);
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            self.content.push_str(text);
                            events.push(StreamEvent::TextDelta(text.to_string()));
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(text) = delta.get("thinking").and_then(Value::as_str) {
                            self.reasoning.push_str(text);
                            events.push(StreamEvent::ReasoningDelta(text.to_string()));
                        }
                    }
                    Some("input_json_delta") => {
                        let index = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                        if let Some(partial) = delta.get("partial_json").and_then(Value::as_str)
                            && let Some(tool) =
                                self.tools.iter_mut().find(|tool| tool.index == index)
                        {
                            tool.input.push_str(partial);
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(usage) = value.get("usage") {
                    self.usage.completion_tokens = usage
                        .get("output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(self.usage.completion_tokens);
                }
                if let Some(reason) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.finish_reason = Some(reason.to_string());
                }
            }
            "message_stop" => {
                self.finished = true;
                self.usage.total_tokens = self.usage.prompt_tokens + self.usage.completion_tokens;
                let tool_calls = self
                    .tools
                    .iter()
                    .map(|tool| ToolCall {
                        id: tool.id.clone(),
                        name: tool.name.clone(),
                        arguments: if tool.input.trim().is_empty() {
                            "{}".to_string()
                        } else {
                            tool.input.clone()
                        },
                    })
                    .collect();
                events.push(StreamEvent::Finished(ChatResponse {
                    content: std::mem::take(&mut self.content),
                    tool_calls,
                    usage: Some(self.usage),
                    finish_reason: self.finish_reason.clone(),
                }));
            }
            "error" => {
                let message = value
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown anthropic stream error");
                bail!("anthropic stream error: {message}");
            }
            _ => {}
        }
        Ok(events)
    }
}

async fn pump(
    state: &mut AnthropicStreamState,
    data: &str,
    tx: &mpsc::Sender<Result<StreamEvent>>,
) -> bool {
    let events = match state.ingest(data) {
        Ok(events) => events,
        Err(err) => {
            let _ = tx.send(Err(err)).await;
            return false;
        }
    };
    for event in events {
        if tx.send(Ok(event)).await.is_err() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ToolSpec;
    use serde_json::json;

    #[test]
    fn converts_messages_and_merges_tool_results() {
        let messages = vec![
            Message::system("be brief"),
            Message::user("hello"),
            Message::assistant(
                Some("checking".to_string()),
                vec![ToolCall {
                    id: "t1".to_string(),
                    name: "read_file".to_string(),
                    arguments: json!({"path": "a.rs"}).to_string(),
                }],
            ),
            Message::tool_result("t1", "file body"),
            Message::tool_result("t1", "more"),
        ];
        let (system, wire) = build_messages(&messages);
        assert_eq!(system.as_deref(), Some("be brief"));
        assert_eq!(wire.len(), 3);
        assert_eq!(wire[1]["role"], "assistant");
        assert_eq!(wire[1]["content"][1]["type"], "tool_use");
        assert_eq!(wire[1]["content"][1]["input"]["path"], "a.rs");
        assert_eq!(wire[2]["role"], "user");
        let results = wire[2]["content"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["type"], "tool_result");
    }

    #[test]
    fn assembles_text_thinking_and_tool_calls() {
        let mut state = AnthropicStreamState::default();
        let mut events = Vec::new();
        for data in [
            json!({"type": "message_start", "message": {"usage": {
                "input_tokens": 10, "cache_read_input_tokens": 100,
                "cache_creation_input_tokens": 20
            }}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "hmm"}}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text"}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "hello"}}),
            json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "t1", "name": "read_file"}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"a.rs\"}"}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 5}}),
            json!({"type": "message_stop"}),
        ] {
            events.extend(state.ingest(&data.to_string()).unwrap());
        }
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::ReasoningDelta(text) if text == "hmm"))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, StreamEvent::TextDelta(text) if text == "hello"))
        );
        let finished = events
            .iter()
            .find_map(|event| match event {
                StreamEvent::Finished(response) => Some(response),
                _ => None,
            })
            .unwrap();
        assert_eq!(finished.content, "hello");
        assert_eq!(finished.tool_calls[0].name, "read_file");
        assert_eq!(finished.tool_calls[0].arguments, "{\"path\":\"a.rs\"}");
        assert_eq!(finished.finish_reason.as_deref(), Some("tool_use"));
        let usage = finished.usage.as_ref().unwrap();
        assert_eq!(usage.total_tokens, 15);
        assert_eq!(usage.cache_read_tokens, 100);
        assert_eq!(usage.cache_write_tokens, 20);
    }

    fn provider() -> Anthropic {
        Anthropic::new(
            &crate::config::ProviderConfig {
                name: "test".to_string(),
                base_url: "https://api.anthropic.com".to_string(),
                api_key: Some("test-key".to_string()),
                ..crate::config::ProviderConfig::default()
            },
            reqwest::Client::new(),
        )
        .unwrap()
    }

    fn request(prompt_cache: bool, effort: Option<&str>) -> ChatRequest {
        ChatRequest {
            model: "claude-sonnet-4-5".to_string(),
            messages: vec![Message::system("be brief"), Message::user("hello")],
            tools: vec![ToolSpec::new(
                "read_file",
                "read a file",
                json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            )],
            temperature: Some(0.2),
            max_tokens: Some(128),
            effort: effort.map(str::to_string),
            prompt_cache,
        }
    }

    #[test]
    fn adds_prompt_cache_breakpoints_and_effort() {
        let body = provider().build_body(&request(true, Some("high")));
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["tools"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(body["output_config"]["effort"], "high");
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["thinking"]["display"], "summarized");
        assert!(body.get("temperature").is_none());
    }

    #[test]
    fn omits_cache_and_effort_when_disabled() {
        let body = provider().build_body(&request(false, None));
        assert!(body["system"].is_string());
        assert!(body["tools"][0].get("cache_control").is_none());
        assert!(
            body["messages"][0]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert!(body.get("output_config").is_none());
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn tool_specs_use_anthropic_input_schema() {
        let spec = ToolSpec::new(
            "read_file",
            "read a file",
            json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        );
        let wire = json!({
            "name": spec.function.name,
            "description": spec.function.description,
            "input_schema": spec.function.parameters,
        });
        assert_eq!(wire["input_schema"]["type"], "object");
    }
}
