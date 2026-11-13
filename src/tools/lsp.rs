//! Language Server Protocol client and navigation tools.
//!
//! Servers are configured per language under `[lsp.servers.<name>]` (or the
//! legacy single `[lsp]` block). Connections are lazy and shared through
//! [`ToolContext`]; each server gets `initialize`, `initialized`, `didOpen`,
//! `didChange`, and on-demand definition/references/symbols/rename requests.

use super::{
    Tool, ToolContext, ToolOutput, optional_bool, optional_u64, required_str, schema_object,
};
use crate::config::LspServerConfig;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Severity {
    Error,
    Warning,
    Information,
    Hint,
}

impl Severity {
    fn from_lsp(value: u64) -> Self {
        match value {
            1 => Severity::Error,
            2 => Severity::Warning,
            4 => Severity::Hint,
            _ => Severity::Information,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Information => "info",
            Severity::Hint => "hint",
        }
    }
}

#[derive(Clone)]
struct Diagnostic {
    line: u64,
    character: u64,
    severity: Severity,
    message: String,
}

/// Shared, lazily-connected language servers.
#[derive(Default)]
pub struct LspManager {
    clients: Mutex<HashMap<String, Arc<Mutex<LspClient>>>>,
}

impl LspManager {
    pub fn new() -> Self {
        Self::default()
    }

    async fn client(
        &self,
        key: &str,
        server: &LspServerConfig,
        cwd: &Path,
    ) -> Result<Arc<Mutex<LspClient>>> {
        let mut clients = self.clients.lock().await;
        if let Some(client) = clients.get(key) {
            return Ok(Arc::clone(client));
        }
        let client = Arc::new(Mutex::new(LspClient::connect(server, cwd).await?));
        clients.insert(key.to_string(), Arc::clone(&client));
        Ok(client)
    }
}

struct LspClient {
    _child: Child,
    stdin: ChildStdin,
    reader: BufReader<ChildStdout>,
    next_id: u64,
    timeout: Duration,
    diagnostics: HashMap<String, Vec<Diagnostic>>,
    versions: HashMap<String, u64>,
}

impl LspClient {
    async fn connect(server: &LspServerConfig, cwd: &Path) -> Result<Self> {
        if server.command.trim().is_empty() {
            bail!("LSP server has no command");
        }
        let mut child = Command::new(&server.command)
            .args(&server.args)
            .current_dir(cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("cannot start language server '{}'", server.command))?;
        let stdin = child.stdin.take().context("language server has no stdin")?;
        let stdout = child
            .stdout
            .take()
            .context("language server has no stdout")?;
        let mut client = Self {
            _child: child,
            stdin,
            reader: BufReader::new(stdout),
            next_id: 1,
            timeout: Duration::from_secs(server.timeout_secs.clamp(1, 120)),
            diagnostics: HashMap::new(),
            versions: HashMap::new(),
        };
        let root_uri = path_to_uri(&find_root(cwd, &server.root_markers));
        client
            .send(&json!({
                "jsonrpc": "2.0",
                "id": client.next_id,
                "method": "initialize",
                "params": {
                    "processId": std::process::id(),
                    "rootUri": root_uri,
                    "capabilities": {
                        "textDocument": {
                            "definition": {},
                            "references": {},
                            "documentSymbol": {},
                            "rename": {},
                            "publishDiagnostics": {}
                        },
                        "workspace": {"symbol": {}}
                    },
                    "clientInfo": {
                        "name": "palicode",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }))
            .await?;
        let id = client.next_id;
        client.next_id += 1;
        client.wait_response(id, "initialize").await?;
        client
            .send(&json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}))
            .await?;
        Ok(client)
    }

    async fn send(&mut self, message: &Value) -> Result<()> {
        let body = serde_json::to_vec(message)?;
        self.stdin
            .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
            .await?;
        self.stdin.write_all(&body).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn wait_response(&mut self, id: u64, method: &str) -> Result<Value> {
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                bail!("language server timed out during {method}");
            }
            let message = tokio::time::timeout(remaining, read_message(&mut self.reader))
                .await
                .with_context(|| format!("language server timed out during {method}"))??
                .with_context(|| format!("language server closed during {method}"))?;
            if message.get("id").and_then(Value::as_u64) == Some(id)
                && message.get("method").is_none()
            {
                return response_result(&message, method);
            }
            self.handle_notification_or_request(&message).await?;
        }
    }

    async fn handle_notification_or_request(&mut self, message: &Value) -> Result<()> {
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        if method == "textDocument/publishDiagnostics" {
            let uri = message
                .pointer("/params/uri")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            self.diagnostics
                .insert(uri, parse_diagnostics_params(message));
            return Ok(());
        }
        if let Some(id) = message.get("id")
            && !method.is_empty()
        {
            // Server-initiated request (configuration, registration, ...).
            self.send(&json!({"jsonrpc": "2.0", "id": id, "result": null}))
                .await?;
        }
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
        self.wait_response(id, method).await
    }

    async fn open_or_change(
        &mut self,
        path: &Path,
        language_id: &str,
        text: &str,
    ) -> Result<String> {
        let uri = path_to_uri(path);
        let version = if let Some(version) = self.versions.get(&uri).copied() {
            let version = version + 1;
            self.versions.insert(uri.clone(), version);
            self.diagnostics.remove(&uri);
            self.send(&json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": {"uri": uri, "version": version},
                    "contentChanges": [{"text": text}]
                }
            }))
            .await?;
            version
        } else {
            self.versions.insert(uri.clone(), 1);
            self.diagnostics.remove(&uri);
            self.send(&json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": uri,
                        "languageId": language_id,
                        "version": 1,
                        "text": text
                    }
                }
            }))
            .await?;
            1
        };
        let _ = version;
        Ok(uri)
    }

    async fn diagnostics_for(&mut self, uri: &str) -> Result<Vec<Diagnostic>> {
        if let Some(diagnostics) = self.diagnostics.get(uri) {
            return Ok(diagnostics.clone());
        }
        let deadline = tokio::time::Instant::now() + self.timeout.min(Duration::from_secs(8));
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let read = tokio::time::timeout(remaining, read_message(&mut self.reader)).await;
            let message = match read {
                Ok(Ok(Some(message))) => message,
                Ok(Ok(None)) => bail!("language server closed while waiting for diagnostics"),
                Ok(Err(err)) => return Err(err),
                Err(_) => break,
            };
            self.handle_notification_or_request(&message).await?;
            if let Some(diagnostics) = self.diagnostics.get(uri) {
                return Ok(diagnostics.clone());
            }
        }
        Ok(Vec::new())
    }
}

fn response_result(message: &Value, method: &str) -> Result<Value> {
    if let Some(error) = message.get("error") {
        let text = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        bail!("language server rejected {method}: {text}");
    }
    Ok(message.get("result").cloned().unwrap_or(Value::Null))
}

fn parse_diagnostics_params(message: &Value) -> Vec<Diagnostic> {
    message
        .pointer("/params/diagnostics")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(parse_diagnostic).collect())
        .unwrap_or_default()
}

fn parse_diagnostic(item: &Value) -> Diagnostic {
    let start = item.pointer("/range/start");
    Diagnostic {
        line: start
            .and_then(|start| start.get("line"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        character: start
            .and_then(|start| start.get("character"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        severity: Severity::from_lsp(item.get("severity").and_then(Value::as_u64).unwrap_or(3)),
        message: item
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("(no message)")
            .to_string(),
    }
}

fn resolve_server(ctx: &ToolContext, path: &Path) -> Result<(String, LspServerConfig, String)> {
    if !ctx.lsp.is_enabled() {
        bail!("LSP tools are disabled in config ([lsp] enabled = false)");
    }
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .with_context(|| format!("{} has no file extension", ctx.display(path)))?;
    ctx.lsp
        .server_for_extension(extension)
        .with_context(|| format!("no LSP server configured for .{extension} files"))
}

async fn client_for(ctx: &ToolContext, path: &Path) -> Result<(Arc<Mutex<LspClient>>, String)> {
    let (name, server, language_id) = resolve_server(ctx, path)?;
    let key = format!("{name}:{}", ctx.cwd.display());
    let client = ctx.lsp_clients.client(&key, &server, &ctx.cwd).await?;
    Ok((client, language_id))
}

fn position(args: &Value) -> Result<(u64, u64)> {
    let line = optional_u64(args, "line")?.unwrap_or(1).max(1) - 1;
    let column = optional_u64(args, "column")?.unwrap_or(1).max(1) - 1;
    Ok((line, column))
}

fn text_position(line: u64, column: u64) -> Value {
    json!({"line": line, "character": column})
}

fn format_location(value: &Value) -> String {
    let uri = value
        .get("uri")
        .or_else(|| value.get("targetUri"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let range = value
        .get("range")
        .or_else(|| value.get("targetSelectionRange"))
        .or_else(|| value.get("targetRange"));
    let line = range
        .and_then(|range| range.pointer("/start/line"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let character = range
        .and_then(|range| range.pointer("/start/character"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    format!("{}:{}:{}", uri_to_display(uri), line + 1, character + 1)
}

fn format_locations(value: &Value) -> String {
    let items = match value {
        Value::Array(items) => items.clone(),
        Value::Null => Vec::new(),
        other => vec![other.clone()],
    };
    if items.is_empty() {
        return "No locations.".to_string();
    }
    items
        .iter()
        .map(format_location)
        .collect::<Vec<_>>()
        .join("\n")
}

fn symbol_kind(kind: u64) -> &'static str {
    match kind {
        1 => "file",
        2 => "module",
        3 => "namespace",
        4 => "package",
        5 => "class",
        6 => "method",
        7 => "property",
        8 => "field",
        9 => "constructor",
        10 => "enum",
        11 => "interface",
        12 => "function",
        13 => "variable",
        14 => "constant",
        15 => "string",
        16 => "number",
        17 => "boolean",
        18 => "array",
        19 => "object",
        20 => "key",
        21 => "null",
        22 => "enum member",
        23 => "struct",
        24 => "event",
        25 => "operator",
        26 => "type parameter",
        _ => "symbol",
    }
}

fn format_symbols(value: &Value) -> String {
    let items = match value {
        Value::Array(items) => items,
        _ => return "No symbols.".to_string(),
    };
    if items.is_empty() {
        return "No symbols.".to_string();
    }
    let mut lines = Vec::new();
    for item in items {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("<unnamed>");
        let kind = item.get("kind").and_then(Value::as_u64).unwrap_or(0);
        let range = item.get("range").or_else(|| {
            item.get("location")
                .and_then(|location| location.get("range"))
        });
        let line = range
            .and_then(|range| range.pointer("/start/line"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let detail = item
            .get("detail")
            .and_then(Value::as_str)
            .filter(|detail| !detail.is_empty())
            .map(|detail| format!(" — {detail}"))
            .unwrap_or_default();
        lines.push(format!(
            "{}:{}  {} ({}){detail}",
            line + 1,
            1,
            name,
            symbol_kind(kind)
        ));
    }
    lines.join("\n")
}

fn uri_to_display(uri: &str) -> String {
    let raw = uri.strip_prefix("file://").unwrap_or(uri);
    let raw = {
        #[cfg(windows)]
        {
            let bytes = raw.as_bytes();
            if bytes.len() >= 3
                && bytes[0] == b'/'
                && bytes[1].is_ascii_alphabetic()
                && bytes[2] == b':'
            {
                &raw[1..]
            } else {
                raw
            }
        }
        #[cfg(not(windows))]
        {
            raw
        }
    };
    let bytes = raw.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(value) = u8::from_str_radix(&raw[index + 1..index + 3], 16)
        {
            output.push(value);
            index += 3;
            continue;
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn find_root(cwd: &Path, markers: &[String]) -> PathBuf {
    if markers.is_empty() {
        return cwd.to_path_buf();
    }
    let mut current = Some(cwd);
    while let Some(directory) = current {
        if markers.iter().any(|marker| directory.join(marker).exists()) {
            return directory.to_path_buf();
        }
        current = directory.parent();
    }
    cwd.to_path_buf()
}

fn path_to_uri(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let mut encoded = String::new();
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'-' | b'_' | b'~' | b':' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    #[cfg(windows)]
    {
        if encoded.len() >= 2
            && encoded.as_bytes()[0].is_ascii_alphabetic()
            && encoded.as_bytes()[1] == b':'
        {
            return format!("file:///{encoded}");
        }
    }
    format!("file://{encoded}")
}

async fn read_message<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<Value>> {
    let mut length = None;
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).await?;
        if read == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some(value) = trimmed.strip_prefix("Content-Length:") {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let Some(length) = length else {
        bail!("language server sent a message without Content-Length");
    };
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).await?;
    let value = serde_json::from_slice(&body).context("invalid JSON from language server")?;
    Ok(Some(value))
}

// ---------------------------------------------------------------------------
// tools
// ---------------------------------------------------------------------------

pub struct LspDiagnostics;

#[async_trait]
impl Tool for LspDiagnostics {
    fn name(&self) -> &'static str {
        "lsp_diagnostics"
    }

    fn description(&self) -> &'static str {
        "Ask the configured language server for diagnostics on one file. Disabled unless \
         [lsp] is enabled or [lsp.servers.<name>] entries exist."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({"path": {"type": "string", "description": "File to check."}}),
            &["path"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    fn category(&self) -> super::ToolCategory {
        super::ToolCategory::Diagnostics
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let path = ctx.resolve(required_str(&args, "path")?)?;
        resolve_server(ctx, &path)?;
        if !path.is_file() {
            bail!("{} is not a file", ctx.display(&path));
        }
        let text = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("cannot read {}", ctx.display(&path)))?;
        let (client, language_id) = client_for(ctx, &path).await?;
        let mut client = client.lock().await;
        let uri = client.open_or_change(&path, &language_id, &text).await?;
        let diagnostics = client.diagnostics_for(&uri).await?;
        if diagnostics.is_empty() {
            return Ok(ToolOutput::text(format!(
                "{}: no diagnostics",
                ctx.display(&path)
            )));
        }
        let mut output = format!(
            "{}: {} diagnostic(s)\n",
            ctx.display(&path),
            diagnostics.len()
        );
        for diagnostic in diagnostics {
            output.push_str(&format!(
                "  {}:{} [{}] {}\n",
                diagnostic.line + 1,
                diagnostic.character + 1,
                diagnostic.severity.as_str(),
                diagnostic.message
            ));
        }
        Ok(ToolOutput::text(output.trim_end().to_string()))
    }
}

pub struct LspDefinition;

#[async_trait]
impl Tool for LspDefinition {
    fn name(&self) -> &'static str {
        "lsp_definition"
    }

    fn description(&self) -> &'static str {
        "Jump to the definition of a symbol at a file position (1-based line/column)."
    }

    fn schema(&self) -> Value {
        position_schema("File containing the symbol.")
    }

    fn read_only(&self) -> bool {
        true
    }

    fn category(&self) -> super::ToolCategory {
        super::ToolCategory::Diagnostics
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let path = ctx.resolve(required_str(&args, "path")?)?;
        resolve_server(ctx, &path)?;
        let text = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("cannot read {}", ctx.display(&path)))?;
        let (line, column) = position(&args)?;
        let (client, language_id) = client_for(ctx, &path).await?;
        let mut client = client.lock().await;
        let uri = client.open_or_change(&path, &language_id, &text).await?;
        let result = client
            .request(
                "textDocument/definition",
                json!({
                    "textDocument": {"uri": uri},
                    "position": text_position(line, column)
                }),
            )
            .await?;
        Ok(ToolOutput::text(format_locations(&result)))
    }
}

pub struct LspReferences;

#[async_trait]
impl Tool for LspReferences {
    fn name(&self) -> &'static str {
        "lsp_references"
    }

    fn description(&self) -> &'static str {
        "Find references to a symbol at a file position (1-based line/column)."
    }

    fn schema(&self) -> Value {
        let mut schema = position_schema("File containing the symbol.");
        if let Some(object) = schema.as_object_mut() {
            object.insert(
                "include_declaration".to_string(),
                json!({"type": "boolean", "description": "Include the declaration. Default true."}),
            );
        }
        schema
    }

    fn read_only(&self) -> bool {
        true
    }

    fn category(&self) -> super::ToolCategory {
        super::ToolCategory::Diagnostics
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let path = ctx.resolve(required_str(&args, "path")?)?;
        resolve_server(ctx, &path)?;
        let text = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("cannot read {}", ctx.display(&path)))?;
        let (line, column) = position(&args)?;
        let include_declaration = optional_bool(&args, "include_declaration", true)?;
        let (client, language_id) = client_for(ctx, &path).await?;
        let mut client = client.lock().await;
        let uri = client.open_or_change(&path, &language_id, &text).await?;
        let result = client
            .request(
                "textDocument/references",
                json!({
                    "textDocument": {"uri": uri},
                    "position": text_position(line, column),
                    "context": {"includeDeclaration": include_declaration}
                }),
            )
            .await?;
        Ok(ToolOutput::text(format_locations(&result)))
    }
}

pub struct LspDocumentSymbols;

#[async_trait]
impl Tool for LspDocumentSymbols {
    fn name(&self) -> &'static str {
        "lsp_document_symbols"
    }

    fn description(&self) -> &'static str {
        "List symbols in one file using the language server."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({"path": {"type": "string", "description": "File to inspect."}}),
            &["path"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    fn category(&self) -> super::ToolCategory {
        super::ToolCategory::Diagnostics
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let path = ctx.resolve(required_str(&args, "path")?)?;
        resolve_server(ctx, &path)?;
        let text = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("cannot read {}", ctx.display(&path)))?;
        let (client, language_id) = client_for(ctx, &path).await?;
        let mut client = client.lock().await;
        let uri = client.open_or_change(&path, &language_id, &text).await?;
        let result = client
            .request(
                "textDocument/documentSymbol",
                json!({"textDocument": {"uri": uri}}),
            )
            .await?;
        Ok(ToolOutput::text(format_symbols(&result)))
    }
}

pub struct LspWorkspaceSymbols;

#[async_trait]
impl Tool for LspWorkspaceSymbols {
    fn name(&self) -> &'static str {
        "lsp_workspace_symbols"
    }

    fn description(&self) -> &'static str {
        "Search workspace symbols by name using the language server."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "query": {"type": "string", "description": "Symbol name or fuzzy query."},
                "path": {"type": "string", "description": "File used to pick the language server."}
            }),
            &["query", "path"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    fn category(&self) -> super::ToolCategory {
        super::ToolCategory::Diagnostics
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let path = ctx.resolve(required_str(&args, "path")?)?;
        resolve_server(ctx, &path)?;
        let query = required_str(&args, "query")?;
        let (client, _language_id) = client_for(ctx, &path).await?;
        let mut client = client.lock().await;
        let result = client
            .request("workspace/symbol", json!({"query": query}))
            .await?;
        Ok(ToolOutput::text(format_symbols(&result)))
    }
}

pub struct LspRename;

#[async_trait]
impl Tool for LspRename {
    fn name(&self) -> &'static str {
        "lsp_rename"
    }

    fn description(&self) -> &'static str {
        "Rename a symbol using the language server. Returns the workspace edit; set apply=true \
         to write the edits to disk."
    }

    fn schema(&self) -> Value {
        let mut schema = position_schema("File containing the symbol.");
        if let Some(object) = schema.as_object_mut() {
            object.insert(
                "new_name".to_string(),
                json!({"type": "string", "description": "Replacement symbol name."}),
            );
            object.insert(
                "apply".to_string(),
                json!({"type": "boolean", "description": "Apply the returned edits. Default false."}),
            );
        }
        schema
    }

    fn category(&self) -> super::ToolCategory {
        super::ToolCategory::Diagnostics
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let path = ctx.resolve(required_str(&args, "path")?)?;
        resolve_server(ctx, &path)?;
        let text = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("cannot read {}", ctx.display(&path)))?;
        let (line, column) = position(&args)?;
        let new_name = required_str(&args, "new_name")?;
        let apply = optional_bool(&args, "apply", false)?;
        let (client, language_id) = client_for(ctx, &path).await?;
        let mut client = client.lock().await;
        let uri = client.open_or_change(&path, &language_id, &text).await?;
        let result = client
            .request(
                "textDocument/rename",
                json!({
                    "textDocument": {"uri": uri},
                    "position": text_position(line, column),
                    "newName": new_name
                }),
            )
            .await?;
        let pretty = serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string());
        if apply {
            let changed = apply_workspace_edit(ctx, &result).await?;
            return Ok(ToolOutput::text(format!(
                "Applied rename to {} file(s): {}\n{}",
                changed.len(),
                changed
                    .iter()
                    .map(|path| ctx.display(path))
                    .collect::<Vec<_>>()
                    .join(", "),
                pretty
            )));
        }
        Ok(ToolOutput::text(pretty))
    }
}

fn position_schema(path_description: &str) -> Value {
    schema_object(
        json!({
            "path": {"type": "string", "description": path_description},
            "line": {"type": "integer", "minimum": 1, "description": "1-based line."},
            "column": {"type": "integer", "minimum": 1, "description": "1-based column."}
        }),
        &["path", "line", "column"],
    )
}

async fn apply_workspace_edit(ctx: &ToolContext, edit: &Value) -> Result<Vec<PathBuf>> {
    let mut per_file: HashMap<String, Vec<Value>> = HashMap::new();
    if let Some(changes) = edit.get("changes").and_then(Value::as_object) {
        for (uri, edits) in changes {
            if let Some(edits) = edits.as_array() {
                per_file
                    .entry(uri.clone())
                    .or_default()
                    .extend(edits.clone());
            }
        }
    }
    if let Some(changes) = edit.get("documentChanges").and_then(Value::as_array) {
        for change in changes {
            let uri = change
                .pointer("/textDocument/uri")
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(edits) = change.get("edits").and_then(Value::as_array) {
                per_file
                    .entry(uri.to_string())
                    .or_default()
                    .extend(edits.clone());
            }
        }
    }
    if per_file.is_empty() {
        bail!("language server returned no workspace edits");
    }

    let mut changed = Vec::new();
    for (uri, mut edits) in per_file {
        let path = PathBuf::from(uri_to_display(&uri));
        let text = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("cannot read {}", path.display()))?;
        edits.sort_by_key(|edit| {
            let start = edit.pointer("/range/start").unwrap_or(&Value::Null);
            (
                std::cmp::Reverse(start.get("line").and_then(Value::as_u64).unwrap_or(0)),
                std::cmp::Reverse(start.get("character").and_then(Value::as_u64).unwrap_or(0)),
            )
        });
        let mut updated = text;
        for edit in edits {
            let start = edit.pointer("/range/start").unwrap_or(&Value::Null);
            let end = edit.pointer("/range/end").unwrap_or(&Value::Null);
            let start = offset_for(&updated, start);
            let end = offset_for(&updated, end).max(start);
            let new_text = edit.get("newText").and_then(Value::as_str).unwrap_or("");
            if start <= updated.len() && end <= updated.len() {
                updated.replace_range(start..end, new_text);
            }
        }
        crate::util::fsio::write_atomic(&path, updated.as_bytes())
            .with_context(|| format!("cannot write {}", path.display()))?;
        changed.push(path);
    }
    let _ = ctx;
    Ok(changed)
}

fn offset_for(text: &str, position: &Value) -> usize {
    let line = position.get("line").and_then(Value::as_u64).unwrap_or(0) as usize;
    let character = position
        .get("character")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let line_start = text
        .split_inclusive('\n')
        .take(line)
        .map(str::len)
        .sum::<usize>();
    let line_text = text.get(line_start..).unwrap_or("");
    let column_bytes: usize = line_text.chars().take(character).map(char::len_utf8).sum();
    (line_start + column_bytes).min(text.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, LspServerConfig};
    use std::io::Cursor;
    use tempfile::tempdir;

    #[test]
    fn parses_diagnostic_payloads() {
        let message = json!({
            "params": {
                "uri": "file:///tmp/a.rs",
                "diagnostics": [
                    {"range": {"start": {"line": 2, "character": 4}}, "severity": 1, "message": "bad"}
                ]
            }
        });
        let diagnostics = parse_diagnostics_params(&message);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].line, 2);
        assert_eq!(diagnostics[0].severity, Severity::Error);
    }

    #[test]
    fn uri_encodes_and_decodes_spaces() {
        assert_eq!(
            path_to_uri(Path::new("/tmp/a b.rs")),
            "file:///tmp/a%20b.rs"
        );
        assert_eq!(uri_to_display("file:///tmp/a%20b.rs"), "/tmp/a b.rs");
    }

    #[cfg(windows)]
    #[test]
    fn windows_uris_have_a_drive_slash() {
        assert_eq!(
            path_to_uri(Path::new(r"C:\repo\a b.rs")),
            "file:///C:/repo/a%20b.rs"
        );
        assert_eq!(uri_to_display("file:///C:/repo/a%20b.rs"), "C:/repo/a b.rs");
    }

    #[tokio::test]
    async fn reads_framed_messages() {
        let body = br#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
        let framed = format!(
            "Content-Length: {}\r\n\r\n{}",
            body.len(),
            String::from_utf8_lossy(body)
        );
        let mut reader = BufReader::new(Cursor::new(framed.into_bytes()));
        let message = read_message(&mut reader).await.unwrap().unwrap();
        assert_eq!(message.get("id").and_then(Value::as_u64), Some(1));
    }

    #[tokio::test]
    async fn disabled_by_default() {
        let dir = tempdir().unwrap();
        let ctx =
            ToolContext::from_config(dir.path(), &crate::config::ToolsConfig::default()).unwrap();
        let error = LspDiagnostics
            .execute(json!({"path": "a.rs"}), &ctx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("disabled"), "{error}");
    }

    #[test]
    fn resolves_per_language_servers() {
        let mut config = Config::default();
        config.lsp.servers.insert(
            "rust".to_string(),
            LspServerConfig {
                command: "rust-analyzer".to_string(),
                ..Default::default()
            },
        );
        let (name, _, language) = config.lsp.server_for_extension("rs").unwrap();
        assert_eq!(name, "rust");
        assert_eq!(language, "rust");
        assert!(config.lsp.server_for_extension("py").is_none());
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

    const FAKE_LSP: &str = r#"
import sys, json

def send(obj):
    body = json.dumps(obj).encode()
    sys.stdout.buffer.write(b"Content-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body)
    sys.stdout.buffer.flush()

def read():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        line = line.decode().strip()
        if not line:
            break
        if line.lower().startswith("content-length:"):
            length = int(line.split(":", 1)[1])
    return json.loads(sys.stdin.buffer.read(length))

def diagnostics(uri, message):
    send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
          "params": {"uri": uri, "diagnostics": [{
              "range": {"start": {"line": 0, "character": 0},
                        "end": {"line": 0, "character": 1}},
              "severity": 1, "message": message}]}})

while True:
    message = read()
    if message is None:
        break
    method = message.get("method")
    mid = message.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "capabilities": {"definitionProvider": True, "referencesProvider": True,
                             "documentSymbolProvider": True, "workspaceSymbolProvider": True,
                             "renameProvider": True}}})
    elif method == "initialized":
        pass
    elif method == "textDocument/didOpen":
        diagnostics(message["params"]["textDocument"]["uri"], "mock diagnostic")
    elif method == "textDocument/didChange":
        diagnostics(message["params"]["textDocument"]["uri"], "mock diagnostic after change")
    elif method == "textDocument/definition":
        uri = message["params"]["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "id": mid, "result": [{
            "uri": uri, "range": {"start": {"line": 0, "character": 0},
                                   "end": {"line": 0, "character": 4}}}]})
    elif method == "textDocument/references":
        uri = message["params"]["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "id": mid, "result": [{
            "uri": uri, "range": {"start": {"line": 1, "character": 2},
                                   "end": {"line": 1, "character": 6}}}]})
    elif method == "textDocument/documentSymbol":
        send({"jsonrpc": "2.0", "id": mid, "result": [{
            "name": "main", "kind": 12, "detail": "fn()",
            "range": {"start": {"line": 0, "character": 0},
                      "end": {"line": 2, "character": 0}},
            "selectionRange": {"start": {"line": 0, "character": 3},
                               "end": {"line": 0, "character": 7}}}]})
    elif method == "workspace/symbol":
        send({"jsonrpc": "2.0", "id": mid, "result": [{
            "name": "main", "kind": 12,
            "location": {"uri": "file:///tmp/a.rs",
                         "range": {"start": {"line": 0, "character": 0},
                                   "end": {"line": 0, "character": 4}}}}]})
    elif method == "textDocument/rename":
        uri = message["params"]["textDocument"]["uri"]
        send({"jsonrpc": "2.0", "id": mid, "result": {"changes": {uri: [{
            "range": {"start": {"line": 0, "character": 3},
                      "end": {"line": 0, "character": 7}},
            "newText": "renamed"}]}}})
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": mid, "result": None})
    elif method == "exit":
        break
    else:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "not found"}})
"#;

    #[tokio::test]
    async fn navigates_with_a_mock_language_server() {
        if !python_available() {
            return;
        }
        let dir = tempdir().unwrap();
        let script = dir.path().join("fake_lsp.py");
        std::fs::write(&script, FAKE_LSP).unwrap();
        let file = dir.path().join("a.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let mut config = Config::default();
        config.lsp.servers.insert(
            "rust".to_string(),
            LspServerConfig {
                command: "python3".to_string(),
                args: vec!["-u".to_string(), script.display().to_string()],
                extensions: vec!["rs".to_string()],
                language_id: "rust".to_string(),
                timeout_secs: 5,
                root_markers: Vec::new(),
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

        let diagnostics = LspDiagnostics
            .execute(json!({"path": "a.rs"}), &ctx)
            .await
            .unwrap();
        assert!(
            diagnostics.content.contains("mock diagnostic"),
            "got: {}",
            diagnostics.content
        );

        let definition = LspDefinition
            .execute(json!({"path": "a.rs", "line": 1, "column": 4}), &ctx)
            .await
            .unwrap();
        assert!(
            definition.content.contains("a.rs:1:1"),
            "got: {}",
            definition.content
        );

        let references = LspReferences
            .execute(json!({"path": "a.rs", "line": 1, "column": 4}), &ctx)
            .await
            .unwrap();
        assert!(
            references.content.contains("a.rs:2:3"),
            "got: {}",
            references.content
        );

        let symbols = LspDocumentSymbols
            .execute(json!({"path": "a.rs"}), &ctx)
            .await
            .unwrap();
        assert!(symbols.content.contains("main"), "got: {}", symbols.content);
        assert!(
            symbols.content.contains("function"),
            "got: {}",
            symbols.content
        );

        let workspace = LspWorkspaceSymbols
            .execute(json!({"path": "a.rs", "query": "main"}), &ctx)
            .await
            .unwrap();
        assert!(
            workspace.content.contains("main"),
            "got: {}",
            workspace.content
        );

        let rename = LspRename
            .execute(
                json!({"path": "a.rs", "line": 1, "column": 4,
                       "new_name": "renamed", "apply": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            rename.content.contains("Applied rename"),
            "got: {}",
            rename.content
        );
        assert!(std::fs::read_to_string(&file).unwrap().contains("renamed"));
    }
}
