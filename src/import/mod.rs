//! Import external agent sessions into palicode's durable session store.
//!
//! Supported inputs:
//! - Claude Code JSONL (`~/.claude/projects/.../<session>.jsonl`)
//! - Codex CLI JSONL (`~/.codex/sessions/.../rollout-*.jsonl`)
//! - OpenCode V2 SQLite (`session_v2` + `session_message`) or a simple JSON
//!   export containing a `messages` array.

use crate::agent::default_system_prompt;
use crate::provider::types::{Message, Role, ToolCall};
use crate::state::{SESSION_IDLE, SessionRecord, StateStore, now_epoch};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use tracing::debug;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ImportSource {
    Claude,
    Opencode,
    Codex,
}

impl ImportSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ImportSource::Claude => "claude",
            ImportSource::Opencode => "opencode",
            ImportSource::Codex => "codex",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ImportOptions {
    pub title: Option<String>,
    /// OpenCode session id. Other sources ignore this and import every file.
    pub session: Option<String>,
    /// Working directory to use when the transcript does not have one, and to
    /// scope imported sessions for `palicode sessions`.
    pub cwd: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportReport {
    pub session: ImportedSessionRecord,
    pub messages: usize,
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportedSessionRecord {
    pub id: String,
    pub title: String,
    pub provider: String,
    pub model: String,
    pub cwd: String,
    pub turns: usize,
}

#[derive(Debug, Clone)]
struct ImportedSession {
    title: Option<String>,
    provider: String,
    model: String,
    cwd: Option<String>,
    messages: Vec<Message>,
}

/// Parse and persist one or more external sessions.
pub fn import(
    source: ImportSource,
    path: &Path,
    options: &ImportOptions,
) -> Result<Vec<ImportReport>> {
    let store = StateStore::open()?;
    import_into(&store, source, path, options)
}

/// Import into a caller-provided store. Used by tests and embedders.
pub fn import_into(
    store: &StateStore,
    source: ImportSource,
    path: &Path,
    options: &ImportOptions,
) -> Result<Vec<ImportReport>> {
    let parsed = match source {
        ImportSource::Claude => parse_claude(path)?,
        ImportSource::Codex => parse_codex(path)?,
        ImportSource::Opencode => parse_opencode(path, options.session.as_deref())?,
    };
    if parsed.is_empty() {
        bail!("no importable sessions found in {}", path.display());
    }

    let mut reports = Vec::new();
    for imported in parsed {
        if imported.messages.is_empty() {
            debug!("skipping external session with no user/assistant messages");
            continue;
        }
        let cwd = imported
            .cwd
            .as_deref()
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
            .unwrap_or_else(|| options.cwd.clone());
        let title = options
            .title
            .clone()
            .or(imported.title)
            .or_else(|| {
                imported.messages.iter().find_map(|message| {
                    (message.role == Role::User)
                        .then_some(message.content.as_deref())
                        .flatten()
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(|text| crate::util::text::one_line(text, 80))
                })
            })
            .unwrap_or_else(|| format!("Imported {} session", source.as_str()));
        let turns = imported
            .messages
            .iter()
            .filter(|message| message.role == Role::User)
            .count();
        let id = format!("imp_{}", uuid::Uuid::new_v4().simple());
        let now = now_epoch();
        let cwd_string = cwd.display().to_string();
        let record = SessionRecord {
            id: id.clone(),
            title: title.clone(),
            provider: imported.provider.clone(),
            model: imported.model.clone(),
            cwd: cwd_string.clone(),
            status: SESSION_IDLE.to_string(),
            turns,
            created_at: now,
            updated_at: now,
        };
        store.insert_session(&record)?;

        let mut messages = vec![Message::system(format!(
            "{}\n\nThis session was imported from {}. Continue from the transcript.",
            default_system_prompt(&cwd),
            source.as_str()
        ))];
        messages.extend(imported.messages);
        store.save_checkpoint(&id, &messages, "import")?;

        reports.push(ImportReport {
            session: ImportedSessionRecord {
                id,
                title,
                provider: imported.provider,
                model: imported.model,
                cwd: cwd_string,
                turns,
            },
            messages: messages.len(),
            source: source.as_str().to_string(),
        });
    }
    if reports.is_empty() {
        bail!("no importable messages found in {}", path.display());
    }
    Ok(reports)
}

fn parse_claude(path: &Path) -> Result<Vec<ImportedSession>> {
    let mut sessions = Vec::new();
    for file in source_files(path)? {
        let values = read_jsonl(&file)?;
        if values.is_empty() {
            continue;
        }
        let mut title = None;
        let mut cwd = None;
        let mut model = String::new();
        let mut messages = Vec::new();
        for value in values {
            let record_type = value.get("type").and_then(Value::as_str).unwrap_or("");
            cwd = cwd.or_else(|| string_field(&value, "cwd"));
            if record_type == "summary" {
                title = title.or_else(|| string_field(&value, "summary"));
                continue;
            }
            if value
                .get("isSidechain")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                continue;
            }
            let Some(message) = value.get("message") else {
                continue;
            };
            let role = message.get("role").and_then(Value::as_str).unwrap_or("");
            model = model
                .is_empty()
                .then(|| string_field(message, "model"))
                .flatten()
                .unwrap_or(model);
            match (record_type, role) {
                ("user", _) => {
                    let (text, tool_results) = claude_user_content(message.get("content"));
                    if !text.trim().is_empty() {
                        messages.push(Message::user(text));
                    }
                    for (id, content) in tool_results {
                        messages.push(Message::tool_result(id, content));
                    }
                }
                ("assistant", _) => {
                    let (text, calls) = claude_assistant_content(message.get("content"));
                    if text.trim().is_empty() && calls.is_empty() {
                        continue;
                    }
                    messages.push(Message::assistant(
                        (!text.trim().is_empty()).then_some(text),
                        calls,
                    ));
                }
                _ => {}
            }
        }
        messages = merge_adjacent_assistant(messages);
        if !messages.is_empty() {
            sessions.push(ImportedSession {
                title,
                provider: "anthropic".to_string(),
                model: if model.is_empty() {
                    "claude".to_string()
                } else {
                    model
                },
                cwd,
                messages,
            });
        }
    }
    Ok(sessions)
}

fn parse_codex(path: &Path) -> Result<Vec<ImportedSession>> {
    let mut sessions = Vec::new();
    for file in source_files(path)? {
        let values = read_jsonl(&file)?;
        if values.is_empty() {
            continue;
        }
        let mut cwd = None;
        let mut model = String::new();
        let mut provider = "openai".to_string();
        let mut response_items = Vec::new();
        let mut event_messages = Vec::new();
        for value in &values {
            let record_type = value.get("type").and_then(Value::as_str).unwrap_or("");
            let Some(payload) = value.get("payload") else {
                continue;
            };
            match record_type {
                "session_meta" => {
                    cwd = cwd.or_else(|| string_field(payload, "cwd"));
                    if let Some(value) = string_field(payload, "model") {
                        model = value;
                    }
                    if let Some(value) = string_field(payload, "provider") {
                        provider = value;
                    }
                }
                "turn_context" => {
                    if let Some(value) = string_field(payload, "model") {
                        model = value;
                    }
                }
                "response_item" => response_items.push(payload.clone()),
                "event_msg" => event_messages.push(payload.clone()),
                _ => {}
            }
        }
        let mut messages = codex_response_items(&response_items);
        if messages.is_empty() {
            messages = codex_event_messages(&event_messages);
        }
        messages = merge_adjacent_assistant(messages);
        if !messages.is_empty() {
            sessions.push(ImportedSession {
                title: None,
                provider,
                model: if model.is_empty() {
                    "gpt-5".to_string()
                } else {
                    model
                },
                cwd,
                messages,
            });
        }
    }
    Ok(sessions)
}

fn parse_opencode(path: &Path, session: Option<&str>) -> Result<Vec<ImportedSession>> {
    let database = if path.is_dir() {
        let candidate = path.join("opencode.db");
        if candidate.is_file() {
            candidate
        } else {
            bail!(
                "no opencode.db in {}; pass the OpenCode database or a JSON export",
                path.display()
            );
        }
    } else {
        path.to_path_buf()
    };
    if is_sqlite(&database) {
        parse_opencode_sqlite(&database, session).map(|session| vec![session])
    } else {
        parse_opencode_json(&database)
    }
}

fn parse_opencode_sqlite(path: &Path, session: Option<&str>) -> Result<ImportedSession> {
    use rusqlite::{Connection, OpenFlags, params};
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("cannot open OpenCode database {}", path.display()))?;
    let (id, title, directory, model) = if let Some(session) = session {
        connection
            .query_row(
                "SELECT id, title, directory, model FROM session_v2 WHERE id=?1",
                params![session],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .with_context(|| format!("OpenCode session '{session}' not found"))?
    } else {
        connection
            .query_row(
                "SELECT id, title, directory, model FROM session_v2 ORDER BY time_updated DESC LIMIT 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .context("OpenCode database has no sessions")?
    };
    let (provider, model) = model
        .as_deref()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .map(|value| {
            (
                string_field(&value, "providerID").unwrap_or_else(|| "opencode".to_string()),
                string_field(&value, "id").unwrap_or_else(|| "unknown".to_string()),
            )
        })
        .unwrap_or_else(|| ("opencode".to_string(), "unknown".to_string()));

    let mut statement = connection.prepare(
        "SELECT type, data FROM session_message
         WHERE session_id=?1 AND type IN ('user', 'assistant')
         ORDER BY seq, time_created",
    )?;
    let rows = statement.query_map(params![id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut messages = Vec::new();
    for row in rows {
        let (kind, data) = row?;
        let data: Value = match serde_json::from_str(&data) {
            Ok(value) => value,
            Err(_) => continue,
        };
        match kind.as_str() {
            "user" => {
                let text = data
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| text_from_content(data.get("content")));
                if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
                    messages.push(Message::user(text));
                }
            }
            "assistant" => {
                let mut text = String::new();
                let mut calls = Vec::new();
                let mut tool_results = Vec::new();
                if let Some(content) = data.get("content").and_then(Value::as_array) {
                    for part in content {
                        match part.get("type").and_then(Value::as_str) {
                            Some("text") => {
                                if let Some(value) = part.get("text").and_then(Value::as_str) {
                                    text.push_str(value);
                                }
                            }
                            Some("tool") => {
                                let id = string_field(part, "id")
                                    .or_else(|| string_field(part, "callID"))
                                    .unwrap_or_else(|| format!("tool-{}", calls.len()));
                                let name = string_field(part, "name")
                                    .unwrap_or_else(|| "tool".to_string());
                                let input = part
                                    .pointer("/state/input")
                                    .cloned()
                                    .unwrap_or_else(|| serde_json::json!({}));
                                calls.push(ToolCall {
                                    id: id.clone(),
                                    name,
                                    arguments: input.to_string(),
                                });
                                let output = part
                                    .pointer("/state/content")
                                    .cloned()
                                    .or_else(|| part.pointer("/state/output").cloned())
                                    .map(|value| {
                                        text_from_content(Some(&value)).unwrap_or_default()
                                    })
                                    .unwrap_or_default();
                                tool_results.push((id, output));
                            }
                            _ => {}
                        }
                    }
                }
                if !text.trim().is_empty() || !calls.is_empty() {
                    messages.push(Message::assistant(
                        (!text.trim().is_empty()).then_some(text),
                        calls,
                    ));
                }
                for (id, output) in tool_results {
                    messages.push(Message::tool_result(id, output));
                }
            }
            _ => {}
        }
    }
    messages = merge_adjacent_assistant(messages);
    if messages.is_empty() {
        bail!("OpenCode session '{id}' has no user/assistant messages");
    }
    Ok(ImportedSession {
        title,
        provider,
        model,
        cwd: directory,
        messages,
    })
}

fn parse_opencode_json(path: &Path) -> Result<Vec<ImportedSession>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read OpenCode export {}", path.display()))?;
    let value: Value = serde_json::from_str(&text)
        .with_context(|| format!("invalid OpenCode JSON in {}", path.display()))?;
    let session = value.get("session").unwrap_or(&value);
    let title = string_field(session, "title");
    let cwd = string_field(session, "directory").or_else(|| string_field(session, "cwd"));
    let (provider, model) = session
        .get("model")
        .and_then(Value::as_object)
        .map(|model| {
            (
                model
                    .get("providerID")
                    .and_then(Value::as_str)
                    .unwrap_or("opencode")
                    .to_string(),
                model
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string(),
            )
        })
        .unwrap_or_else(|| ("opencode".to_string(), "unknown".to_string()));
    let raw_messages = value
        .get("messages")
        .and_then(Value::as_array)
        .or_else(|| value.as_array())
        .context("OpenCode JSON export has no messages array")?;
    let mut messages = Vec::new();
    for item in raw_messages {
        let role = item.get("role").and_then(Value::as_str).unwrap_or("");
        let text = item
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| text_from_content(item.get("content")))
            .unwrap_or_default();
        match role {
            "user" if !text.trim().is_empty() => messages.push(Message::user(text)),
            "assistant" if !text.trim().is_empty() => {
                messages.push(Message::assistant(Some(text), Vec::new()))
            }
            _ => {}
        }
    }
    if messages.is_empty() {
        bail!("OpenCode export contains no user/assistant messages");
    }
    Ok(vec![ImportedSession {
        title,
        provider,
        model,
        cwd,
        messages,
    }])
}

fn codex_response_items(items: &[Value]) -> Vec<Message> {
    let mut messages = Vec::new();
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                let role = item.get("role").and_then(Value::as_str).unwrap_or("");
                let text = text_from_content(item.get("content")).unwrap_or_default();
                if text.trim().is_empty() {
                    continue;
                }
                match role {
                    "user" => messages.push(Message::user(text)),
                    "assistant" => {
                        messages.push(Message::assistant(Some(text), Vec::new()));
                    }
                    _ => {}
                }
            }
            Some("function_call") => {
                let id = string_field(item, "call_id")
                    .or_else(|| string_field(item, "id"))
                    .unwrap_or_else(|| format!("call-{}", messages.len()));
                let name = string_field(item, "name").unwrap_or_else(|| "tool".to_string());
                let arguments = item
                    .get("arguments")
                    .map(|value| {
                        value
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| value.to_string())
                    })
                    .unwrap_or_else(|| "{}".to_string());
                push_tool_call(
                    &mut messages,
                    ToolCall {
                        id,
                        name,
                        arguments,
                    },
                );
            }
            Some("function_call_output") => {
                let id = string_field(item, "call_id").unwrap_or_default();
                let output = item
                    .get("output")
                    .map(|value| {
                        value
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| value.to_string())
                    })
                    .unwrap_or_default();
                messages.push(Message::tool_result(id, output));
            }
            _ => {}
        }
    }
    messages
}

fn codex_event_messages(items: &[Value]) -> Vec<Message> {
    let mut messages = Vec::new();
    for item in items {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        let text = item
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| item.get("text").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();
        if text.trim().is_empty() {
            continue;
        }
        match kind {
            "user_message" => messages.push(Message::user(text)),
            "agent_message" => messages.push(Message::assistant(Some(text), Vec::new())),
            _ => {}
        }
    }
    messages
}

fn push_tool_call(messages: &mut Vec<Message>, call: ToolCall) {
    if let Some(last) = messages.last_mut()
        && last.role == Role::Assistant
    {
        last.tool_calls.push(call);
        return;
    }
    messages.push(Message::assistant(None, vec![call]));
}

fn claude_user_content(content: Option<&Value>) -> (String, Vec<(String, String)>) {
    let mut text = String::new();
    let mut results = Vec::new();
    match content {
        Some(Value::String(value)) => text.push_str(value),
        Some(Value::Array(blocks)) => {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(value) = block.get("text").and_then(Value::as_str) {
                            text.push_str(value);
                        }
                    }
                    Some("tool_result") => {
                        let id = string_field(block, "tool_use_id").unwrap_or_default();
                        let content = text_from_content(block.get("content"))
                            .unwrap_or_else(|| "[tool result unavailable]".to_string());
                        results.push((id, content));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    (text, results)
}

fn claude_assistant_content(content: Option<&Value>) -> (String, Vec<ToolCall>) {
    let mut text = String::new();
    let mut calls = Vec::new();
    match content {
        Some(Value::String(value)) => text.push_str(value),
        Some(Value::Array(blocks)) => {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(value) = block.get("text").and_then(Value::as_str) {
                            text.push_str(value);
                        }
                    }
                    Some("tool_use") => {
                        let id = string_field(block, "id").unwrap_or_default();
                        let name =
                            string_field(block, "name").unwrap_or_else(|| "tool".to_string());
                        let input = block
                            .get("input")
                            .cloned()
                            .unwrap_or_else(|| serde_json::json!({}));
                        calls.push(ToolCall {
                            id,
                            name,
                            arguments: input.to_string(),
                        });
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    (text, calls)
}

fn text_from_content(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    let array = content.as_array()?;
    let text = array
        .iter()
        .filter_map(|item| {
            item.get("text")
                .and_then(Value::as_str)
                .or_else(|| item.get("content").and_then(Value::as_str))
                .or_else(|| item.get("output").and_then(Value::as_str))
        })
        .collect::<Vec<_>>()
        .join("\n");
    (!text.is_empty()).then_some(text)
}

fn merge_adjacent_assistant(messages: Vec<Message>) -> Vec<Message> {
    let mut merged: Vec<Message> = Vec::new();
    for message in messages {
        if message.role == Role::Assistant
            && let Some(last) = merged.last_mut()
            && last.role == Role::Assistant
        {
            if let Some(content) = message.content
                && !content.trim().is_empty()
            {
                if let Some(existing) = &mut last.content {
                    existing.push_str(&content);
                } else {
                    last.content = Some(content);
                }
            }
            last.tool_calls.extend(message.tool_calls);
            continue;
        }
        merged.push(message);
    }
    merged
}

fn source_files(path: &Path) -> Result<Vec<PathBuf>> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    if !path.is_dir() {
        bail!("{} does not exist", path.display());
    }
    let mut files = Vec::new();
    collect_jsonl(path, &mut files)?;
    files.sort();
    if files.is_empty() {
        bail!("no .jsonl transcripts found in {}", path.display());
    }
    Ok(files)
}

fn collect_jsonl(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl(&path, files)?;
        } else if path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("jsonl"))
        {
            files.push(path);
        }
    }
    Ok(())
}

fn read_jsonl(path: &Path) -> Result<Vec<Value>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read transcript {}", path.display()))?;
    let mut values = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(value) => values.push(value),
            Err(err) => {
                tracing::warn!(path = %path.display(), line = index + 1, error = %err, "skipping invalid JSONL record");
            }
        }
    }
    Ok(values)
}

fn is_sqlite(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 16];
    file.read_exact(&mut header).is_ok() && &header == b"SQLite format 3\0"
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|value| !value.trim().is_empty())
}
