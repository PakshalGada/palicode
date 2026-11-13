//! Minimal MCP (Model Context Protocol) client over stdio.
//!
//! Implements resources, tools, and prompts (`*/list` and read/call/get).
//! Servers are configured under `[mcp.servers.<name>]` with a command, args,
//! and optional env; connections are established lazily on first use.

use super::{Tool, ToolContext, ToolOutput, optional_str, schema_object};
use crate::config::McpServerConfig;
use crate::util::text::truncate_middle;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

const DEFAULT_TIMEOUT_SECS: u64 = 30;

type PendingResponses =
    Arc<Mutex<HashMap<u64, tokio::sync::oneshot::Sender<Result<Value, String>>>>>;

#[derive(Debug, Clone)]
pub struct McpResource {
    pub server: String,
    pub uri: String,
    pub name: String,
    pub description: Option<String>,
    pub mime_type: Option<String>,
}

#[derive(Debug, Clone)]
pub struct McpContent {
    pub uri: String,
    pub mime_type: Option<String>,
    pub text: Option<String>,
    /// Base64 payload for binary resources.
    pub blob: Option<String>,
}

/// One live server connection (stdio or streamable HTTP).
struct McpClient {
    name: String,
    transport: Transport,
}

enum Transport {
    Stdio(StdioTransport),
    Http(HttpTransport),
    LegacySse(LegacySseTransport),
}

struct StdioTransport {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    timeout: Duration,
}

struct LegacySseTransport {
    client: reqwest::Client,
    endpoint: String,
    next_id: u64,
    timeout: Duration,
    headers: std::collections::BTreeMap<String, String>,
    token: Option<String>,
    pending: PendingResponses,
    task: tokio::task::JoinHandle<()>,
}

struct HttpTransport {
    client: reqwest::Client,
    url: String,
    session_id: Option<String>,
    next_id: u64,
    timeout: Duration,
    headers: std::collections::BTreeMap<String, String>,
    token: Option<String>,
    protocol_version: &'static str,
    server: String,
    config: McpServerConfig,
}

impl McpClient {
    async fn connect(name: &str, config: &McpServerConfig) -> Result<Self> {
        let timeout = Duration::from_secs(
            config
                .timeout_secs
                .unwrap_or(DEFAULT_TIMEOUT_SECS)
                .clamp(1, 300),
        );
        let transport_kind = config.transport.to_ascii_lowercase();
        let legacy_sse = matches!(
            transport_kind.as_str(),
            "sse" | "legacy_sse" | "http_sse_legacy"
        );
        let use_http = !legacy_sse
            && (config
                .url
                .as_deref()
                .is_some_and(|url| !url.trim().is_empty())
                || matches!(
                    transport_kind.as_str(),
                    "http" | "http_sse" | "streamable_http"
                ));
        if legacy_sse {
            let transport = LegacySseTransport::connect(name, config, timeout).await?;
            let mut client = Self {
                name: name.to_string(),
                transport: Transport::LegacySse(transport),
            };
            client.handshake(name).await?;
            return Ok(client);
        }
        if use_http {
            let url = config
                .url
                .as_deref()
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .with_context(|| format!("mcp server '{name}' uses HTTP but has no url"))?
                .to_string();
            let token = auth_token(name, config);
            let transport = HttpTransport {
                client: reqwest::Client::builder()
                    .build()
                    .context("cannot build MCP HTTP client")?,
                url,
                session_id: None,
                next_id: 1,
                timeout,
                headers: config.headers.clone(),
                token,
                protocol_version: "2025-03-26",
                server: name.to_string(),
                config: config.clone(),
            };
            let mut client = Self {
                name: name.to_string(),
                transport: Transport::Http(transport),
            };
            client.handshake(name).await?;
            return Ok(client);
        }

        if config.command.trim().is_empty() {
            bail!("mcp server '{name}' has no command or url");
        }
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .with_context(|| format!("cannot start mcp server '{name}' ({})", config.command))?;
        let stdin = child
            .stdin
            .take()
            .with_context(|| format!("mcp server '{name}' has no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .with_context(|| format!("mcp server '{name}' has no stdout"))?;
        let transport = StdioTransport {
            _child: child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
            timeout,
        };
        let mut client = Self {
            name: name.to_string(),
            transport: Transport::Stdio(transport),
        };
        client.handshake(name).await?;
        Ok(client)
    }

    async fn handshake(&mut self, name: &str) -> Result<()> {
        let version = match &self.transport {
            Transport::Stdio(_) => "2024-11-05",
            Transport::Http(_) => "2025-03-26",
            Transport::LegacySse(_) => "2024-11-05",
        };
        self.request(
            "initialize",
            json!({
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": {
                    "name": "palicode",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )
        .await
        .with_context(|| format!("mcp server '{name}' failed the initialize handshake"))?;
        self.notify("notifications/initialized", json!({})).await?;
        Ok(())
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let message = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        match &mut self.transport {
            Transport::Stdio(stdio) => stdio.send(&message).await,
            Transport::Http(http) => http.notify(&message).await,
            Transport::LegacySse(sse) => sse.notify(&message).await,
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        match &mut self.transport {
            Transport::Stdio(stdio) => stdio.request(method, params).await,
            Transport::Http(http) => http.request(method, params).await,
            Transport::LegacySse(sse) => sse.request(method, params).await,
        }
        .map_err(|error| anyhow::anyhow!("mcp server '{}' rejected {method}: {error:#}", self.name))
    }
}

impl StdioTransport {
    async fn send(&mut self, value: &Value) -> Result<()> {
        let mut payload = serde_json::to_vec(value).context("cannot encode MCP message")?;
        payload.push(b'\n');
        self.stdin
            .write_all(&payload)
            .await
            .context("cannot write to MCP server")?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await?;

        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                bail!("timed out waiting for {method}");
            }
            let mut line = String::new();
            let read = tokio::time::timeout(remaining, self.stdout.read_line(&mut line))
                .await
                .with_context(|| format!("timed out waiting for {method}"))?
                .context("cannot read from MCP server")?;
            if read == 0 {
                bail!("server closed the connection during {method}");
            }
            let Ok(message) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            return parse_response(&message, method);
        }
    }
}

impl HttpTransport {
    fn auth_header_names(&self) -> bool {
        self.headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("authorization"))
    }

    fn build_request(&self, body: &Value) -> reqwest::RequestBuilder {
        let mut request = self
            .client
            .post(&self.url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", self.protocol_version)
            .timeout(self.timeout)
            .json(body);
        if let Some(session) = &self.session_id {
            request = request.header("mcp-session-id", session);
        }
        for (key, value) in &self.headers {
            request = request.header(key, value);
        }
        if !self.auth_header_names()
            && let Some(token) = &self.token
        {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        request
    }

    fn capture_session(&mut self, response: &reqwest::Response) {
        if let Some(session) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
        {
            self.session_id = Some(session.to_string());
        }
    }

    async fn notify(&mut self, message: &Value) -> Result<()> {
        for attempt in 0..2 {
            if self.config.oauth && self.should_refresh() {
                let _ = self.refresh().await;
            }
            let response = self
                .build_request(message)
                .send()
                .await
                .context("MCP HTTP notification failed")?;
            self.capture_session(&response);
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED && self.config.oauth && attempt == 0 {
                let _ = response.bytes().await;
                self.refresh().await?;
                continue;
            }
            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                bail!("notification failed with {status}: {}", body.trim());
            }
            return Ok(());
        }
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        for attempt in 0..2 {
            if self.config.oauth && self.should_refresh() {
                let _ = self.refresh().await;
            }
            let response = self
                .build_request(&body)
                .send()
                .await
                .context("MCP HTTP request failed")?;
            self.capture_session(&response);
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED && self.config.oauth && attempt == 0 {
                let _ = response.bytes().await;
                self.refresh().await?;
                continue;
            }
            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            let text = response
                .text()
                .await
                .context("cannot read MCP HTTP response")?;
            if !status.is_success() {
                if status == reqwest::StatusCode::ACCEPTED
                    || status == reqwest::StatusCode::NO_CONTENT
                {
                    return Ok(Value::Null);
                }
                bail!(
                    "HTTP {status}: {}",
                    text.trim().chars().take(500).collect::<String>()
                );
            }
            if text.trim().is_empty() {
                return Ok(Value::Null);
            }
            if content_type.contains("text/event-stream") {
                return parse_sse_response(&text, id);
            }
            return parse_json_response(&text, id);
        }
        bail!("MCP HTTP request was rejected after refreshing the token")
    }

    fn should_refresh(&self) -> bool {
        crate::credentials::mcp_credential_for(&self.server)
            .and_then(|credential| credential.expires_at)
            .is_some_and(|expires| expires <= unix_now() + 60)
    }

    async fn refresh(&mut self) -> Result<()> {
        let credential = crate::credentials::mcp_credential_for(&self.server)
            .with_context(|| format!("no stored MCP credential for '{}'", self.server))?;
        let refresh_token = credential
            .refresh_token
            .as_deref()
            .filter(|token| !token.trim().is_empty())
            .with_context(|| format!("MCP token for '{}' has no refresh token", self.server))?;
        let token_url = self.config.oauth_token_url.trim();
        if token_url.is_empty() {
            bail!(
                "MCP token for '{}' expired and mcp.servers.{}.oauth_token_url is not set",
                self.server,
                self.server
            );
        }
        let mut form = format!(
            "grant_type=refresh_token&refresh_token={}",
            url_encode(refresh_token)
        );
        if !self.config.oauth_client_id.trim().is_empty() {
            form.push_str(&format!(
                "&client_id={}",
                url_encode(self.config.oauth_client_id.trim())
            ));
        }
        if !self.config.oauth_scope.trim().is_empty() {
            form.push_str(&format!(
                "&scope={}",
                url_encode(self.config.oauth_scope.trim())
            ));
        }
        if !self.config.oauth_client_secret_env.trim().is_empty()
            && let Ok(secret) = std::env::var(&self.config.oauth_client_secret_env)
            && !secret.trim().is_empty()
        {
            form.push_str(&format!("&client_secret={}", url_encode(secret.trim())));
        }
        let response = self
            .client
            .post(token_url)
            .header("content-type", "application/x-www-form-urlencoded")
            .timeout(self.timeout)
            .body(form)
            .send()
            .await
            .with_context(|| format!("MCP token refresh failed for '{}'", self.server))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!(
                "MCP token refresh for '{}' returned {status}: {}",
                self.server,
                text.trim().chars().take(500).collect::<String>()
            );
        }
        let value: Value =
            serde_json::from_str(&text).context("invalid MCP token refresh response")?;
        let access_token = value
            .get("access_token")
            .and_then(Value::as_str)
            .context("MCP token refresh response has no access_token")?;
        let refresh_token = value.get("refresh_token").and_then(Value::as_str);
        let expires_at = value
            .get("expires_in")
            .and_then(Value::as_u64)
            .map(|seconds| unix_now() + seconds as i64);
        crate::credentials::update_mcp_access_token(
            &self.server,
            access_token,
            refresh_token,
            expires_at,
        )?;
        self.token = Some(access_token.to_string());
        Ok(())
    }
}

impl LegacySseTransport {
    async fn connect(name: &str, config: &McpServerConfig, timeout: Duration) -> Result<Self> {
        let url = config
            .url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .with_context(|| format!("mcp server '{name}' uses SSE but has no url"))?
            .to_string();
        let client = reqwest::Client::builder()
            .build()
            .context("cannot build MCP SSE client")?;
        let token = auth_token(name, config);
        let mut request = client
            .get(&url)
            .header("accept", "text/event-stream")
            .timeout(timeout);
        for (key, value) in &config.headers {
            request = request.header(key, value);
        }
        if !config
            .headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("authorization"))
            && let Some(token) = &token
        {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("cannot open MCP SSE stream for '{name}'"))?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!(
                "MCP SSE stream for '{name}' returned {status}: {}",
                body.trim().chars().take(500).collect::<String>()
            );
        }
        let mut stream = Box::pin(response.bytes_stream());
        let mut parser = SseFrameParser::default();
        let endpoint = tokio::time::timeout(timeout, async {
            loop {
                let chunk = stream
                    .next()
                    .await
                    .context("MCP SSE stream ended before the endpoint event")?
                    .context("MCP SSE stream failed before the endpoint event")?;
                for frame in parser.push(&chunk) {
                    if frame.event == "endpoint" {
                        return Ok::<String, anyhow::Error>(frame.data);
                    }
                }
            }
        })
        .await
        .with_context(|| format!("MCP SSE stream for '{name}' timed out waiting for endpoint"))??;
        let base = reqwest::Url::parse(&url).context("invalid MCP SSE url")?;
        let endpoint = base
            .join(endpoint.trim())
            .with_context(|| format!("invalid MCP SSE endpoint '{}'", endpoint.trim()))?
            .to_string();
        let pending: PendingResponses = Arc::new(Mutex::new(HashMap::new()));
        let pending_task = Arc::clone(&pending);
        let task = tokio::spawn(async move {
            for frame in parser.drain() {
                dispatch_frame(frame, &pending_task).await;
            }
            while let Some(chunk) = stream.next().await {
                let Ok(chunk) = chunk else {
                    break;
                };
                for frame in parser.push(&chunk) {
                    dispatch_frame(frame, &pending_task).await;
                }
            }
            let mut pending = pending_task.lock().await;
            for (_, sender) in pending.drain() {
                let _ = sender.send(Err("MCP SSE stream closed".to_string()));
            }
        });
        Ok(Self {
            client,
            endpoint,
            next_id: 1,
            timeout,
            headers: config.headers.clone(),
            token,
            pending,
            task,
        })
    }

    fn post(&self, message: &Value) -> reqwest::RequestBuilder {
        let mut request = self
            .client
            .post(&self.endpoint)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .timeout(self.timeout)
            .json(message);
        for (key, value) in &self.headers {
            request = request.header(key, value);
        }
        if !self
            .headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("authorization"))
            && let Some(token) = &self.token
        {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        request
    }

    async fn notify(&mut self, message: &Value) -> Result<()> {
        let response = self
            .post(message)
            .send()
            .await
            .context("MCP SSE notification failed")?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!("MCP SSE notification returned {status}: {}", body.trim());
        }
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.pending.lock().await.insert(id, sender);
        let response = match self.post(&message).send().await {
            Ok(response) => response,
            Err(error) => {
                self.pending.lock().await.remove(&id);
                return Err(error).context("MCP SSE request failed");
            }
        };
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            self.pending.lock().await.remove(&id);
            bail!("MCP SSE request returned {status}: {}", body.trim());
        }
        match tokio::time::timeout(self.timeout, receiver).await {
            Ok(Ok(Ok(message))) => parse_response(&message, method),
            Ok(Ok(Err(error))) => bail!("{error}"),
            Ok(Err(_)) => bail!("MCP SSE response channel closed during {method}"),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                bail!("MCP SSE request timed out during {method}")
            }
        }
    }
}

impl Drop for LegacySseTransport {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn dispatch_frame(frame: SseFrame, pending: &PendingResponses) {
    if frame.data.trim().is_empty() {
        return;
    }
    let Ok(message) = serde_json::from_str::<Value>(&frame.data) else {
        return;
    };
    let Some(id) = message.get("id").and_then(Value::as_u64) else {
        return;
    };
    if let Some(sender) = pending.lock().await.remove(&id) {
        let _ = sender.send(Ok(message));
    }
}

#[derive(Default)]
struct SseFrameParser {
    buffer: Vec<u8>,
}

#[derive(Debug)]
struct SseFrame {
    event: String,
    data: String,
}

impl SseFrameParser {
    fn push(&mut self, chunk: &[u8]) -> Vec<SseFrame> {
        self.buffer.extend_from_slice(chunk);
        let mut frames = Vec::new();
        while let Some((index, separator)) = find_sse_boundary(&self.buffer) {
            let raw: Vec<u8> = self.buffer.drain(..index + separator).collect();
            if let Some(frame) = parse_sse_frame(&raw) {
                frames.push(frame);
            }
        }
        frames
    }

    fn drain(&mut self) -> Vec<SseFrame> {
        if self.buffer.is_empty() {
            return Vec::new();
        }
        self.buffer.extend_from_slice(b"\n\n");
        self.push(&[])
    }
}

fn find_sse_boundary(buffer: &[u8]) -> Option<(usize, usize)> {
    let mut index = 0;
    while index < buffer.len() {
        if buffer[index] == b'\n' {
            if buffer.get(index + 1) == Some(&b'\n') {
                return Some((index, 2));
            }
            if buffer.get(index + 1) == Some(&b'\r') && buffer.get(index + 2) == Some(&b'\n') {
                return Some((index, 3));
            }
        }
        index += 1;
    }
    None
}

fn parse_sse_frame(raw: &[u8]) -> Option<SseFrame> {
    let text = String::from_utf8_lossy(raw);
    let mut event = "message".to_string();
    let mut data = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(value) = line.strip_prefix("event:") {
            event = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("data:") {
            data.push(value.strip_prefix(' ').unwrap_or(value).to_string());
        }
    }
    if data.is_empty() {
        return None;
    }
    Some(SseFrame {
        event,
        data: data.join("\n"),
    })
}

fn auth_token(name: &str, config: &McpServerConfig) -> Option<String> {
    if config.oauth {
        crate::credentials::mcp_token_for(name)
    } else if !config.token_env.trim().is_empty() {
        std::env::var(&config.token_env)
            .ok()
            .filter(|value| !value.trim().is_empty())
    } else {
        None
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn url_encode(value: &str) -> String {
    let mut output = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                output.push(byte as char)
            }
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
    output
}

fn parse_response(message: &Value, method: &str) -> Result<Value> {
    if let Some(error) = message.get("error") {
        let text = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        bail!("{method} failed: {text}");
    }
    Ok(message.get("result").cloned().unwrap_or(Value::Null))
}

fn parse_json_response(text: &str, id: u64) -> Result<Value> {
    let value: Value = serde_json::from_str(text).context("invalid JSON from MCP server")?;
    match &value {
        Value::Array(items) => {
            for message in items {
                if message.get("id").and_then(Value::as_u64) == Some(id) {
                    return parse_response(message, "request");
                }
            }
        }
        _ if value.get("id").and_then(Value::as_u64) == Some(id) => {
            return parse_response(&value, "request");
        }
        _ => {}
    }
    // Some servers return the result object directly without an id.
    if let Some(result) = message_result(&value) {
        return Ok(result);
    }
    if value.get("error").is_some() {
        return parse_response(&value, "request");
    }
    Ok(value)
}

fn message_result(value: &Value) -> Option<Value> {
    if value.get("error").is_some() {
        return None;
    }
    value.get("result").cloned()
}

fn parse_sse_response(text: &str, id: u64) -> Result<Value> {
    for block in text.split("\n\n") {
        let mut data = String::new();
        for line in block.lines() {
            if let Some(rest) = line.strip_prefix("data:") {
                data.push_str(rest.trim_start());
            }
        }
        if data.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        if message.get("id").and_then(Value::as_u64) == Some(id) {
            return parse_response(&message, "request");
        }
    }
    bail!("MCP SSE response did not include a result for request {id}")
}

impl McpClient {
    async fn list_resources(&mut self) -> Result<Vec<McpResource>> {
        let mut resources = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let result = self.request("resources/list", params).await?;
            if let Some(items) = result.get("resources").and_then(Value::as_array) {
                for item in items {
                    let Some(uri) = item.get("uri").and_then(Value::as_str) else {
                        continue;
                    };
                    resources.push(McpResource {
                        server: self.name.clone(),
                        uri: uri.to_string(),
                        name: item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or(uri)
                            .to_string(),
                        description: item
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        mime_type: item
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    });
                }
            }
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(resources)
    }

    async fn read_resource(&mut self, uri: &str) -> Result<Vec<McpContent>> {
        let result = self
            .request("resources/read", json!({ "uri": uri }))
            .await?;
        let mut contents = Vec::new();
        if let Some(items) = result.get("contents").and_then(Value::as_array) {
            for item in items {
                contents.push(McpContent {
                    uri: item
                        .get("uri")
                        .and_then(Value::as_str)
                        .unwrap_or(uri)
                        .to_string(),
                    mime_type: item
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    text: item.get("text").and_then(Value::as_str).map(str::to_string),
                    blob: item.get("blob").and_then(Value::as_str).map(str::to_string),
                });
            }
        }
        if contents.is_empty() {
            bail!("mcp server '{}' returned no content for {uri}", self.name);
        }
        Ok(contents)
    }

    async fn list_tools(&mut self) -> Result<Vec<Value>> {
        let result = self.request("tools/list", json!({})).await?;
        Ok(result
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    async fn call_tool(&mut self, tool: &str, arguments: Value) -> Result<Value> {
        self.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        )
        .await
    }

    async fn list_prompts(&mut self) -> Result<Vec<Value>> {
        let result = self.request("prompts/list", json!({})).await?;
        Ok(result
            .get("prompts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    async fn get_prompt(&mut self, name: &str, arguments: Value) -> Result<Value> {
        self.request(
            "prompts/get",
            json!({ "name": name, "arguments": arguments }),
        )
        .await
    }
}

/// Lazy connection manager shared through [`ToolContext`].
pub struct McpManager {
    servers: std::collections::BTreeMap<String, McpServerConfig>,
    clients: Mutex<HashMap<String, Arc<Mutex<McpClient>>>>,
}

impl McpManager {
    pub fn new(servers: std::collections::BTreeMap<String, McpServerConfig>) -> Self {
        Self {
            servers,
            clients: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    pub fn server_names(&self) -> Vec<&str> {
        self.servers.keys().map(String::as_str).collect()
    }

    fn server(&self, name: &str) -> Result<&McpServerConfig> {
        self.servers
            .get(name)
            .with_context(|| format!("unknown mcp server '{name}'"))
    }

    async fn client(&self, name: &str) -> Result<Arc<Mutex<McpClient>>> {
        let config = self.server(name)?.clone();
        let mut clients = self.clients.lock().await;
        if let Some(client) = clients.get(name) {
            return Ok(Arc::clone(client));
        }
        let client = McpClient::connect(name, &config).await?;
        let client = Arc::new(Mutex::new(client));
        clients.insert(name.to_string(), Arc::clone(&client));
        Ok(client)
    }

    pub async fn list_resources(&self, only: Option<&str>) -> Result<Vec<McpResource>> {
        if self.servers.is_empty() {
            bail!("no MCP servers are configured ([mcp.servers.<name>])");
        }
        let names: Vec<String> = match only {
            Some(name) => {
                self.server(name)?;
                vec![name.to_string()]
            }
            None => self.servers.keys().cloned().collect(),
        };
        let mut resources = Vec::new();
        let mut errors = Vec::new();
        for name in names {
            let client = match self.client(&name).await {
                Ok(client) => client,
                Err(err) => {
                    errors.push(format!("{name}: {err:#}"));
                    continue;
                }
            };
            let mut client = client.lock().await;
            match client.list_resources().await {
                Ok(mut items) => resources.append(&mut items),
                Err(err) => errors.push(format!("{name}: {err:#}")),
            }
        }
        if resources.is_empty() && !errors.is_empty() {
            bail!("MCP resource listing failed: {}", errors.join("; "));
        }
        if !errors.is_empty() {
            resources.push(McpResource {
                server: "<warning>".to_string(),
                uri: String::new(),
                name: format!("some servers failed: {}", errors.join("; ")),
                description: None,
                mime_type: None,
            });
        }
        Ok(resources)
    }

    pub async fn read_resource(&self, server: &str, uri: &str) -> Result<Vec<McpContent>> {
        let client = self.client(server).await?;
        let mut client = client.lock().await;
        client.read_resource(uri).await
    }

    async fn each_server(&self, only: Option<&str>) -> Result<Vec<String>> {
        if self.servers.is_empty() {
            bail!("no MCP servers are configured ([mcp.servers.<name>])");
        }
        Ok(match only {
            Some(name) => {
                self.server(name)?;
                vec![name.to_string()]
            }
            None => self.servers.keys().cloned().collect(),
        })
    }

    pub async fn list_tools(&self, only: Option<&str>) -> Result<Vec<(String, Value)>> {
        let names = self.each_server(only).await?;
        let mut tools = Vec::new();
        let mut errors = Vec::new();
        for name in names {
            let client = match self.client(&name).await {
                Ok(client) => client,
                Err(err) => {
                    errors.push(format!("{name}: {err:#}"));
                    continue;
                }
            };
            let mut client = client.lock().await;
            match client.list_tools().await {
                Ok(items) => {
                    for item in items {
                        tools.push((name.clone(), item));
                    }
                }
                Err(err) => errors.push(format!("{name}: {err:#}")),
            }
        }
        if tools.is_empty() && !errors.is_empty() {
            bail!("MCP tool listing failed: {}", errors.join("; "));
        }
        if !errors.is_empty() {
            tools.push((
                "<warning>".to_string(),
                json!({"description": format!("some servers failed: {}", errors.join("; "))}),
            ));
        }
        Ok(tools)
    }

    pub async fn call_tool(&self, server: &str, tool: &str, arguments: Value) -> Result<Value> {
        let client = self.client(server).await?;
        let mut client = client.lock().await;
        client.call_tool(tool, arguments).await
    }

    pub async fn list_prompts(&self, only: Option<&str>) -> Result<Vec<(String, Value)>> {
        let names = self.each_server(only).await?;
        let mut prompts = Vec::new();
        let mut errors = Vec::new();
        for name in names {
            let client = match self.client(&name).await {
                Ok(client) => client,
                Err(err) => {
                    errors.push(format!("{name}: {err:#}"));
                    continue;
                }
            };
            let mut client = client.lock().await;
            match client.list_prompts().await {
                Ok(items) => {
                    for item in items {
                        prompts.push((name.clone(), item));
                    }
                }
                Err(err) => errors.push(format!("{name}: {err:#}")),
            }
        }
        if prompts.is_empty() && !errors.is_empty() {
            bail!("MCP prompt listing failed: {}", errors.join("; "));
        }
        if !errors.is_empty() {
            prompts.push((
                "<warning>".to_string(),
                json!({"description": format!("some servers failed: {}", errors.join("; "))}),
            ));
        }
        Ok(prompts)
    }

    pub async fn get_prompt(&self, server: &str, name: &str, arguments: Value) -> Result<Value> {
        let client = self.client(server).await?;
        let mut client = client.lock().await;
        client.get_prompt(name, arguments).await
    }
}

// ---------------------------------------------------------------------------
// tools
// ---------------------------------------------------------------------------

pub struct ListMcpResources;

#[async_trait]
impl Tool for ListMcpResources {
    fn name(&self) -> &'static str {
        "list_mcp_resources"
    }

    fn description(&self) -> &'static str {
        "List resources (documents, records, schemas) exposed by configured MCP servers. \
         Use read_mcp_resource with a listed uri to fetch one."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "server": {
                    "type": "string",
                    "description": "Only list resources from this MCP server. Defaults to all configured servers."
                }
            }),
            &[],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        if ctx.mcp.is_empty() {
            return Ok(ToolOutput::text(
                "No MCP servers are configured. Add [mcp.servers.<name>] entries with command/args to config.toml.",
            ));
        }
        let server = optional_str(&args, "server").filter(|name| !name.trim().is_empty());
        let resources = ctx.mcp.list_resources(server).await?;
        if resources.is_empty() {
            return Ok(ToolOutput::text("No MCP resources are available."));
        }
        let mut output = String::new();
        for resource in &resources {
            if resource.server == "<warning>" {
                output.push_str(&format!("warning: {}\n", resource.name));
                continue;
            }
            output.push_str(&format!(
                "{}/{}  {}  {}\n",
                resource.server,
                resource.name,
                resource.uri,
                resource.mime_type.as_deref().unwrap_or("")
            ));
            if let Some(description) = &resource.description {
                output.push_str(&format!("  {description}\n"));
            }
        }
        let mut result = ToolOutput::text(output.trim_end().to_string());
        result.metadata.truncated = Some(false);
        Ok(result)
    }
}

pub struct ReadMcpResource;

#[async_trait]
impl Tool for ReadMcpResource {
    fn name(&self) -> &'static str {
        "read_mcp_resource"
    }

    fn description(&self) -> &'static str {
        "Read one resource from an MCP server by server name and uri (as returned by \
         list_mcp_resources). Text resources are returned inline; binary blobs are summarized."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "server": {"type": "string", "description": "MCP server name from config."},
                "uri": {"type": "string", "description": "Resource uri to read."}
            }),
            &["server", "uri"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        if ctx.mcp.is_empty() {
            bail!("no MCP servers are configured ([mcp.servers.<name>])");
        }
        let server = optional_str(&args, "server")
            .map(str::trim)
            .filter(|server| !server.is_empty())
            .context("missing required string argument 'server'")?;
        let uri = optional_str(&args, "uri")
            .map(str::trim)
            .filter(|uri| !uri.is_empty())
            .context("missing required string argument 'uri'")?;

        let contents = ctx.mcp.read_resource(server, uri).await?;
        let mut output = String::new();
        for (index, content) in contents.iter().enumerate() {
            if contents.len() > 1 {
                output.push_str(&format!("--- content {} ---\n", index + 1));
            }
            output.push_str(&format!("uri: {}\n", content.uri));
            if let Some(mime) = &content.mime_type {
                output.push_str(&format!("mime: {mime}\n"));
            }
            if let Some(text) = &content.text {
                output.push_str(text);
                if !text.ends_with('\n') {
                    output.push('\n');
                }
            } else if let Some(blob) = &content.blob {
                output.push_str(&format!(
                    "(binary resource, {} base64 chars; use read_media on a saved copy for images)\n",
                    blob.len()
                ));
            }
            output.push('\n');
        }
        Ok(ToolOutput::text(output.trim_end().to_string()))
    }
}

pub struct ListMcpTools;

#[async_trait]
impl Tool for ListMcpTools {
    fn name(&self) -> &'static str {
        "list_mcp_tools"
    }

    fn description(&self) -> &'static str {
        "List tools exposed by configured MCP servers. Use call_mcp_tool with the server and \
         tool name to invoke one."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "server": {"type": "string", "description": "Only list tools from this MCP server. Defaults to all."}
            }),
            &[],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        if ctx.mcp.is_empty() {
            return Ok(ToolOutput::text(
                "No MCP servers are configured. Add [mcp.servers.<name>] entries to config.toml.",
            ));
        }
        let server = optional_str(&args, "server").filter(|name| !name.trim().is_empty());
        let tools = ctx.mcp.list_tools(server).await?;
        if tools.is_empty() {
            return Ok(ToolOutput::text("No MCP tools are available."));
        }
        let mut output = String::new();
        for (server, tool) in &tools {
            if server == "<warning>" {
                output.push_str(&format!(
                    "warning: {}\n",
                    tool.get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                ));
                continue;
            }
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("<unnamed>");
            let description = tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            output.push_str(&format!("{server}/{name}  {description}\n"));
            if let Some(schema) = tool.get("inputSchema") {
                let compact = serde_json::to_string(schema).unwrap_or_default();
                output.push_str(&format!("  schema: {}\n", truncate_middle(&compact, 400)));
            }
        }
        Ok(ToolOutput::text(output.trim_end().to_string()))
    }
}

pub struct CallMcpTool;

#[async_trait]
impl Tool for CallMcpTool {
    fn name(&self) -> &'static str {
        "call_mcp_tool"
    }

    fn description(&self) -> &'static str {
        "Invoke a tool exposed by an MCP server. This is treated as a mutating action and goes \
         through the normal approval rules."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "server": {"type": "string", "description": "MCP server name from config."},
                "tool": {"type": "string", "description": "Tool name from list_mcp_tools."},
                "arguments": {
                    "type": "object",
                    "description": "Arguments object matching the tool input schema."
                }
            }),
            &["server", "tool"],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        if ctx.mcp.is_empty() {
            bail!("no MCP servers are configured ([mcp.servers.<name>])");
        }
        let server = optional_str(&args, "server")
            .map(str::trim)
            .filter(|server| !server.is_empty())
            .context("missing required string argument 'server'")?;
        let tool = optional_str(&args, "tool")
            .map(str::trim)
            .filter(|tool| !tool.is_empty())
            .context("missing required string argument 'tool'")?;
        let arguments = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let result = ctx.mcp.call_tool(server, tool, arguments).await?;
        let text = serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string());
        Ok(ToolOutput::text(truncate_middle(
            &text,
            ctx.max_output_bytes,
        )))
    }
}

pub struct ListMcpPrompts;

#[async_trait]
impl Tool for ListMcpPrompts {
    fn name(&self) -> &'static str {
        "list_mcp_prompts"
    }

    fn description(&self) -> &'static str {
        "List prompt templates exposed by configured MCP servers."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "server": {"type": "string", "description": "Only list prompts from this MCP server. Defaults to all."}
            }),
            &[],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        if ctx.mcp.is_empty() {
            return Ok(ToolOutput::text(
                "No MCP servers are configured. Add [mcp.servers.<name>] entries to config.toml.",
            ));
        }
        let server = optional_str(&args, "server").filter(|name| !name.trim().is_empty());
        let prompts = ctx.mcp.list_prompts(server).await?;
        if prompts.is_empty() {
            return Ok(ToolOutput::text("No MCP prompts are available."));
        }
        let mut output = String::new();
        for (server, prompt) in &prompts {
            if server == "<warning>" {
                output.push_str(&format!(
                    "warning: {}\n",
                    prompt
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                ));
                continue;
            }
            let name = prompt
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("<unnamed>");
            let description = prompt
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            output.push_str(&format!("{server}/{name}  {description}\n"));
        }
        Ok(ToolOutput::text(output.trim_end().to_string()))
    }
}

pub struct GetMcpPrompt;

#[async_trait]
impl Tool for GetMcpPrompt {
    fn name(&self) -> &'static str {
        "get_mcp_prompt"
    }

    fn description(&self) -> &'static str {
        "Fetch a prompt template from an MCP server, including its rendered messages."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "server": {"type": "string", "description": "MCP server name from config."},
                "name": {"type": "string", "description": "Prompt name from list_mcp_prompts."},
                "arguments": {
                    "type": "object",
                    "description": "Prompt arguments object."
                }
            }),
            &["server", "name"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        if ctx.mcp.is_empty() {
            bail!("no MCP servers are configured ([mcp.servers.<name>])");
        }
        let server = optional_str(&args, "server")
            .map(str::trim)
            .filter(|server| !server.is_empty())
            .context("missing required string argument 'server'")?;
        let name = optional_str(&args, "name")
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .context("missing required string argument 'name'")?;
        let arguments = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let result = ctx.mcp.get_prompt(server, name, arguments).await?;
        let text = serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string());
        Ok(ToolOutput::text(truncate_middle(
            &text,
            ctx.max_output_bytes,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ToolsConfig;
    use serde_json::json;
    use tempfile::tempdir;

    fn context(root: &std::path::Path) -> ToolContext {
        ToolContext::from_config(root, &ToolsConfig::default()).unwrap()
    }

    #[tokio::test]
    async fn tools_report_missing_servers() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let listed = ListMcpResources.execute(json!({}), &ctx).await.unwrap();
        assert!(
            listed.content.contains("No MCP servers"),
            "{}",
            listed.content
        );
        let err = ReadMcpResource
            .execute(json!({"server": "x", "uri": "y"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no MCP servers"));
    }

    #[tokio::test]
    async fn rejects_unknown_server() {
        let dir = tempdir().unwrap();
        let mut ctx = context(dir.path());
        let mut servers = std::collections::BTreeMap::new();
        servers.insert(
            "known".to_string(),
            McpServerConfig {
                command: "/bin/true".to_string(),
                ..Default::default()
            },
        );
        ctx.mcp = Arc::new(McpManager::new(servers));
        let err = ReadMcpResource
            .execute(json!({"server": "other", "uri": "y"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown mcp server"));
    }

    fn python_available() -> bool {
        std::process::Command::new("python3")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    const FAKE_SERVER: &str = r#"
import sys, json

def send(obj):
    print(json.dumps(obj), flush=True)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    message = json.loads(line)
    method = message.get("method")
    mid = message.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "serverInfo": {"name": "fake", "version": "1"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "resources/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"resources": [
            {"uri": "mem://doc-a", "name": "doc-a",
             "description": "first document", "mimeType": "text/plain"}]}})
    elif method == "resources/read":
        send({"jsonrpc": "2.0", "id": mid, "result": {"contents": [
            {"uri": "mem://doc-a", "mimeType": "text/plain",
             "text": "hello from mcp"}]}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "echo", "description": "Echo text back",
             "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}]}})
    elif method == "tools/call":
        params = message.get("params") or {}
        args = params.get("arguments") or {}
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "content": [{"type": "text", "text": "echo: " + str(args.get("text", ""))}],
            "isError": False}})
    elif method == "prompts/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"prompts": [
            {"name": "review", "description": "Review a file",
             "arguments": [{"name": "path", "required": True}]}]}})
    elif method == "prompts/get":
        params = message.get("params") or {}
        args = params.get("arguments") or {}
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "description": "Review a file",
            "messages": [{"role": "user", "content": {
                "type": "text", "text": "review " + str(args.get("path", ""))}}]}})
    else:
        send({"jsonrpc": "2.0", "id": mid,
              "error": {"code": -32601, "message": "method not found"}})
"#;

    #[tokio::test]
    async fn lists_and_reads_resources_from_a_stdio_server() {
        if !python_available() {
            return;
        }
        let dir = tempdir().unwrap();
        let script = dir.path().join("fake_mcp.py");
        std::fs::write(&script, FAKE_SERVER).unwrap();

        let mut config = crate::config::Config::default();
        config.mcp.servers.insert(
            "fake".to_string(),
            McpServerConfig {
                command: "python3".to_string(),
                args: vec!["-u".to_string(), script.display().to_string()],
                ..Default::default()
            },
        );
        let ctx = ToolContext::from_config_full(
            dir.path(),
            &config.tools,
            &config.web,
            &config.lsp,
            &config.sandbox,
            &config.mcp,
            true,
        )
        .unwrap();

        let listed = ListMcpResources.execute(json!({}), &ctx).await.unwrap();
        assert!(
            listed.content.contains("mem://doc-a"),
            "got: {}",
            listed.content
        );
        assert!(listed.content.contains("first document"));

        let read = ReadMcpResource
            .execute(json!({"server": "fake", "uri": "mem://doc-a"}), &ctx)
            .await
            .unwrap();
        assert!(
            read.content.contains("hello from mcp"),
            "got: {}",
            read.content
        );

        let registry = crate::tools::ToolRegistry::for_config(&config);
        assert!(registry.get("list_mcp_resources").is_some());
        assert!(registry.get("read_mcp_resource").is_some());

        let tools = ListMcpTools.execute(json!({}), &ctx).await.unwrap();
        assert!(
            tools.content.contains("fake/echo"),
            "got: {}",
            tools.content
        );
        let called = CallMcpTool
            .execute(
                json!({"server": "fake", "tool": "echo", "arguments": {"text": "hi"}}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            called.content.contains("echo: hi"),
            "got: {}",
            called.content
        );

        let prompts = ListMcpPrompts.execute(json!({}), &ctx).await.unwrap();
        assert!(prompts.content.contains("fake/review"));
        let prompt = GetMcpPrompt
            .execute(
                json!({"server": "fake", "name": "review", "arguments": {"path": "src/lib.rs"}}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(prompt.content.contains("review src/lib.rs"));

        assert!(registry.get("list_mcp_tools").is_some());
        assert!(registry.get("call_mcp_tool").is_some());
        assert!(registry.get("list_mcp_prompts").is_some());
        assert!(registry.get("get_mcp_prompt").is_some());
    }

    async fn mock_http_mcp(
        headers: axum::http::HeaderMap,
        axum::Json(body): axum::Json<Value>,
    ) -> axum::response::Response {
        use axum::http::{StatusCode, header};
        use axum::response::IntoResponse;
        let id = body.get("id").cloned().unwrap_or(Value::Null);
        let method = body.get("method").and_then(Value::as_str).unwrap_or("");
        if method != "initialize"
            && method != "notifications/initialized"
            && headers
                .get("mcp-session-id")
                .and_then(|value| value.to_str().ok())
                != Some("sess-1")
        {
            return StatusCode::BAD_REQUEST.into_response();
        }
        match method {
            "initialize" => {
                assert!(headers.contains_key("mcp-protocol-version"));
                let mut response = axum::Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "mock-http", "version": "1"}
                    }
                }))
                .into_response();
                response.headers_mut().insert(
                    "mcp-session-id",
                    axum::http::HeaderValue::from_static("sess-1"),
                );
                response
            }
            "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
            "tools/list" => axum::Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"tools": [{
                    "name": "echo",
                    "description": "Echo text",
                    "inputSchema": {"type": "object"}
                }]}
            }))
            .into_response(),
            "tools/call" => {
                let text = body
                    .pointer("/params/arguments/text")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let payload = format!(
                    "data: {}\n\n",
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": format!("echo: {text}")}],
                            "isError": false
                        }
                    })
                );
                ([(header::CONTENT_TYPE, "text/event-stream")], payload).into_response()
            }
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }

    #[tokio::test]
    async fn lists_and_calls_tools_over_http_with_sse_responses() {
        use axum::routing::post;

        let app = axum::Router::new().route("/mcp", post(mock_http_mcp));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.mcp.servers.insert(
            "remote".to_string(),
            McpServerConfig {
                url: Some(format!("http://{addr}/mcp")),
                transport: "http".to_string(),
                ..Default::default()
            },
        );
        let ctx = ToolContext::from_config_full(
            dir.path(),
            &config.tools,
            &config.web,
            &config.lsp,
            &config.sandbox,
            &config.mcp,
            true,
        )
        .unwrap();

        let tools = ListMcpTools.execute(json!({}), &ctx).await.unwrap();
        assert!(
            tools.content.contains("remote/echo"),
            "got: {}",
            tools.content
        );

        let called = CallMcpTool
            .execute(
                json!({"server": "remote", "tool": "echo", "arguments": {"text": "hello"}}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            called.content.contains("echo: hello"),
            "got: {}",
            called.content
        );
    }

    async fn mock_oauth_mcp(
        headers: axum::http::HeaderMap,
        axum::Json(body): axum::Json<Value>,
    ) -> axum::response::Response {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        let authorized = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            == Some("Bearer fresh-token");
        if !authorized {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let id = body.get("id").cloned().unwrap_or(Value::Null);
        match body.get("method").and_then(Value::as_str).unwrap_or("") {
            "initialize" => axum::Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"protocolVersion": "2025-03-26", "capabilities": {}}
            }))
            .into_response(),
            "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
            "tools/list" => axum::Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"tools": [{"name": "echo", "description": "Echo"}]}
            }))
            .into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }

    async fn mock_token_endpoint(body: String) -> axum::response::Json<Value> {
        assert!(body.contains("refresh_token=old-refresh"), "body: {body}");
        assert!(body.contains("client_id=client"), "body: {body}");
        axum::Json(json!({
            "access_token": "fresh-token",
            "refresh_token": "fresh-refresh",
            "expires_in": 3600,
            "token_type": "Bearer"
        }))
    }

    #[tokio::test]
    async fn refreshes_an_expired_oauth_token_from_credentials() {
        use axum::routing::post;

        let app = axum::Router::new()
            .route("/mcp", post(mock_oauth_mcp))
            .route("/token", post(mock_token_endpoint));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let credentials_path = dir.path().join("credentials.toml");
        // Tests that mutate process env are isolated to this single test.
        unsafe { std::env::set_var("PALICODE_CREDENTIALS", &credentials_path) };
        crate::credentials::set_mcp_token("remote", "stale-token", Some("old-refresh"), None)
            .unwrap();

        let mut config = crate::config::Config::default();
        config.mcp.servers.insert(
            "remote".to_string(),
            McpServerConfig {
                url: Some(format!("http://{addr}/mcp")),
                transport: "http".to_string(),
                oauth: true,
                oauth_token_url: format!("http://{addr}/token"),
                oauth_client_id: "client".to_string(),
                ..Default::default()
            },
        );
        let ctx = ToolContext::from_config_full(
            dir.path(),
            &config.tools,
            &config.web,
            &config.lsp,
            &config.sandbox,
            &config.mcp,
            true,
        )
        .unwrap();

        let tools = ListMcpTools.execute(json!({}), &ctx).await.unwrap();
        assert!(
            tools.content.contains("remote/echo"),
            "got: {}",
            tools.content
        );
        let stored = crate::credentials::mcp_credential_for("remote").unwrap();
        assert_eq!(stored.access_token, "fresh-token");
        assert_eq!(stored.refresh_token.as_deref(), Some("fresh-refresh"));
        assert!(stored.expires_at.is_some());

        unsafe { std::env::remove_var("PALICODE_CREDENTIALS") };
    }

    type SseSender =
        tokio::sync::mpsc::Sender<Result<axum::response::sse::Event, std::convert::Infallible>>;

    #[derive(Clone, Default)]
    struct LegacySseState {
        sender: Arc<tokio::sync::Mutex<Option<SseSender>>>,
    }

    async fn legacy_sse_stream(
        axum::extract::State(state): axum::extract::State<LegacySseState>,
    ) -> axum::response::sse::Sse<
        impl futures_util::Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>,
    > {
        use axum::response::sse::{Event, Sse};
        let (tx, rx) = tokio::sync::mpsc::channel(32);
        *state.sender.lock().await = Some(tx.clone());
        let _ = tx
            .send(Ok(Event::default().event("endpoint").data("/messages")))
            .await;
        let stream = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::default())
    }

    async fn legacy_sse_messages(
        axum::extract::State(state): axum::extract::State<LegacySseState>,
        axum::Json(body): axum::Json<Value>,
    ) -> axum::http::StatusCode {
        use axum::http::StatusCode;
        use axum::response::sse::Event;
        let id = body.get("id").cloned().unwrap_or(Value::Null);
        let method = body.get("method").and_then(Value::as_str).unwrap_or("");
        let result = match method {
            "initialize" => json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "legacy-mock", "version": "1"}
            }),
            "tools/list" => json!({
                "tools": [{"name": "echo", "description": "Echo", "inputSchema": {"type": "object"}}]
            }),
            "tools/call" => {
                let text = body
                    .pointer("/params/arguments/text")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                json!({"content": [{"type": "text", "text": format!("echo: {text}")}]})
            }
            _ => Value::Null,
        };
        if method != "notifications/initialized" {
            let message = json!({"jsonrpc": "2.0", "id": id, "result": result});
            if let Some(sender) = state.sender.lock().await.as_ref() {
                let _ = sender
                    .send(Ok(Event::default()
                        .event("message")
                        .data(message.to_string())))
                    .await;
            }
        }
        StatusCode::ACCEPTED
    }

    #[tokio::test]
    async fn lists_and_calls_tools_over_legacy_sse() {
        use axum::routing::{get, post};

        let state = LegacySseState::default();
        let app = axum::Router::new()
            .route("/sse", get(legacy_sse_stream))
            .route("/messages", post(legacy_sse_messages))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.mcp.servers.insert(
            "legacy".to_string(),
            McpServerConfig {
                url: Some(format!("http://{addr}/sse")),
                transport: "sse".to_string(),
                timeout_secs: Some(5),
                ..Default::default()
            },
        );
        let ctx = ToolContext::from_config_full(
            dir.path(),
            &config.tools,
            &config.web,
            &config.lsp,
            &config.sandbox,
            &config.mcp,
            true,
        )
        .unwrap();

        let tools = ListMcpTools.execute(json!({}), &ctx).await.unwrap();
        assert!(
            tools.content.contains("legacy/echo"),
            "got: {}",
            tools.content
        );

        let called = CallMcpTool
            .execute(
                json!({"server": "legacy", "tool": "echo", "arguments": {"text": "hello"}}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            called.content.contains("echo: hello"),
            "got: {}",
            called.content
        );
    }
}
