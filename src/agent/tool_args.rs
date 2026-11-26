//! Repair malformed tool calls emitted by small or local models.
//!
//! The pipeline is deliberately deterministic:
//!
//! 1. resolve the tool name (case/separator drift, aliases, typos),
//! 2. extract a JSON object from fences, prose, or tags,
//! 3. sanitize JSON-ish syntax (single quotes, bare keys/values, trailing
//!    commas, Python literals),
//! 4. coerce values to the tool's schema (aliases, types, defaults),
//! 5. on failure return a compact schema hint plus the closest tool names.
//!
//! Valid calls pass through untouched and produce no notes.

use serde_json::{Map, Value, json};
use std::collections::HashSet;

/// A tool call after repair.
#[derive(Debug, Clone, PartialEq)]
pub struct RepairedCall {
    pub name: String,
    pub arguments: Value,
    /// What changed, in order. Empty for an already-valid call.
    pub notes: Vec<String>,
}

impl RepairedCall {
    pub fn was_repaired(&self) -> bool {
        !self.notes.is_empty()
    }

    pub fn note(&self) -> Option<String> {
        (!self.notes.is_empty()).then(|| self.notes.join("; "))
    }
}

/// Why a call could not be repaired. `message` is fed back to the model.
#[derive(Debug, Clone, PartialEq)]
pub struct RepairFailure {
    pub message: String,
}

/// A tool call recovered from assistant text instead of a `tool_calls` field.
#[derive(Debug, Clone, PartialEq)]
pub struct ContentToolCall {
    pub name: String,
    /// Raw argument text, still subject to the normal repair pipeline.
    pub arguments: String,
    /// Assistant text left over after removing the call envelope.
    pub remainder: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum NameResolution {
    Exact(String),
    Repaired { name: String, note: String },
    Unknown { suggestions: Vec<String> },
}

/// Resolve a requested tool name against the tools actually available.
pub fn resolve_name(requested: &str, known_tools: &[&'static str]) -> NameResolution {
    let requested = clean_tool_name(requested);
    let normalized = normalize(&requested);
    if normalized.is_empty() {
        return NameResolution::Unknown {
            suggestions: closest_names("", known_tools),
        };
    }

    // Exact (case/separator-insensitive) match.
    if let Some(name) = known_tools
        .iter()
        .find(|name| normalize(name) == normalized)
    {
        if *name == requested {
            return NameResolution::Exact(name.to_string());
        }
        return NameResolution::Repaired {
            name: name.to_string(),
            note: format!("normalized tool name '{requested}' to '{name}'"),
        };
    }

    // Common aliases and shorthands.
    if let Some(target) = alias_target(&normalized)
        && let Some(name) = known_tools
            .iter()
            .find(|name| **name == target || normalize(name) == target)
    {
        return NameResolution::Repaired {
            name: name.to_string(),
            note: format!("mapped tool '{requested}' to '{name}'"),
        };
    }

    // Typos. Keep the threshold tight so an unrelated name never executes.
    let Some((candidate, distance)) = known_tools
        .iter()
        .map(|name| (*name, edit_distance(&normalized, &normalize(name))))
        .min_by_key(|(_, distance)| *distance)
    else {
        return NameResolution::Unknown {
            suggestions: Vec::new(),
        };
    };
    let limit = (requested.chars().count() / 3).clamp(1, 3);
    if distance <= limit {
        return NameResolution::Repaired {
            name: candidate.to_string(),
            note: format!("corrected tool '{requested}' to '{candidate}'"),
        };
    }

    NameResolution::Unknown {
        suggestions: closest_names(&normalized, known_tools),
    }
}

/// Repair a raw `(name, arguments)` pair from a provider.
///
/// `schema_for` returns the JSON schema for a (resolved) tool name. It is a
/// closure so this module does not depend on the tool registry type.
pub fn repair_tool_call(
    requested_name: &str,
    raw_arguments: &str,
    known_tools: &[&'static str],
    schema_for: impl Fn(&str) -> Option<Value>,
) -> Result<RepairedCall, RepairFailure> {
    let mut notes = Vec::new();
    let name = match resolve_name(requested_name, known_tools) {
        NameResolution::Exact(name) => name,
        NameResolution::Repaired { name, note } => {
            push_note(&mut notes, note);
            name
        }
        NameResolution::Unknown { suggestions } => {
            return Err(RepairFailure {
                message: unknown_tool_message(requested_name, &suggestions),
            });
        }
    };

    let schema = schema_for(&name);
    let (arguments, argument_notes) =
        repair_arguments(raw_arguments, schema.as_ref()).map_err(|error| RepairFailure {
            message: format!(
                "tool '{name}' arguments are not usable: {error}\n[hint] {}",
                schema_hint(&name, schema.as_ref())
            ),
        })?;
    for note in argument_notes {
        push_note(&mut notes, note);
    }
    Ok(RepairedCall {
        name,
        arguments,
        notes,
    })
}

/// Repair argument text into a JSON object.
pub fn repair_arguments(raw: &str, schema: Option<&Value>) -> Result<(Value, Vec<String>), String> {
    let mut notes = Vec::new();
    let text = extract_json(raw, &mut notes);

    // A JSON string containing JSON (`"{\"path\":\"a\"}"`).
    let mut value = match serde_json::from_str::<Value>(&text) {
        Ok(value) => value,
        Err(_) => parse_json_like(&text, &mut notes)?,
    };
    if let Value::String(inner) = &value
        && looks_like_json(inner)
        && let Ok(parsed) = serde_json::from_str::<Value>(inner.trim())
    {
        value = parsed;
        push_note(&mut notes, "unwrapped a JSON string".to_string());
    }

    // Some runtimes wrap the real arguments in a single key.
    if let Value::Object(object) = &value
        && let Some(inner) = unwrap_arguments(object, schema)
    {
        value = inner;
        push_note(&mut notes, "unwrapped nested arguments".to_string());
    }

    if let Some(schema) = schema {
        coerce(&mut value, schema, &mut notes, "")?;
    } else if !value.is_object() {
        return Err("arguments must be a JSON object".to_string());
    }
    if !value.is_object() {
        return Err("arguments must be a JSON object".to_string());
    }
    Ok((value, notes))
}

/// Recover a tool call that the model wrote into the assistant text.
///
/// Only clear envelopes are accepted: `<tool_call>`/`<function_call>` tags, a
/// lone fenced JSON block, or a bare envelope whose objects only contain
/// tool-call keys. Ordinary prose containing an example JSON object is left
/// alone.
pub fn parse_content_tool_call(content: &str) -> Option<ContentToolCall> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }

    for (open, close) in [
        ("<tool_call>", "</tool_call>"),
        ("<function_call>", "</function_call>"),
    ] {
        if let (Some(start), Some(end)) = (trimmed.find(open), trimmed.find(close)) {
            let body_start = start + open.len();
            if end > body_start {
                let body = &trimmed[body_start..end];
                if let Some((name, arguments)) = parse_envelope(body) {
                    let mut remainder = String::new();
                    remainder.push_str(trimmed[..start].trim());
                    remainder.push_str(trimmed[end + close.len()..].trim());
                    return Some(ContentToolCall {
                        name,
                        arguments,
                        remainder: tidy_remainder(&remainder),
                    });
                }
            }
        }
    }

    if let Some(rest) = trimmed.strip_prefix("<|python_tag|>")
        && let Some((name, arguments)) = parse_envelope(rest)
    {
        return Some(ContentToolCall {
            name,
            arguments,
            remainder: String::new(),
        });
    }

    // `<function=read_file>{"path":"a"}</function>`
    if let Some(start) = trimmed.find("<function=")
        && let Some(open_end) = trimmed[start..].find('>')
        && let Some(close) = trimmed.find("</function>")
    {
        let name_start = start + "<function=".len();
        let name_end = start + open_end;
        if name_end <= name_start {
            return None;
        }
        let name = trimmed[name_start..name_end].trim();
        let body_start = name_end + 1;
        if close > body_start && !name.is_empty() {
            return Some(ContentToolCall {
                name: name.to_string(),
                arguments: trimmed[body_start..close].trim().to_string(),
                remainder: tidy_remainder(trimmed[close + "</function>".len()..].trim()),
            });
        }
    }

    // A fenced block that is only a tool-call envelope.
    if let Some((body, outside)) = single_fenced_block(trimmed)
        && outside.trim().is_empty()
        && let Some((name, arguments)) = parse_envelope(&body)
    {
        return Some(ContentToolCall {
            name,
            arguments,
            remainder: String::new(),
        });
    }

    // A bare envelope at the start of the message, followed by prose at most.
    if trimmed.starts_with('{')
        && let Some((slice, end)) = first_balanced(trimmed)
        && let Some((name, arguments)) = parse_envelope(slice)
    {
        let remainder = tidy_remainder(trimmed[end..].trim());
        return Some(ContentToolCall {
            name,
            arguments,
            remainder,
        });
    }

    None
}

// ---------------------------------------------------------------------------
// Name handling
// ---------------------------------------------------------------------------

fn clean_tool_name(requested: &str) -> String {
    let mut name = requested.trim().trim_matches('"').trim().to_string();
    // Strip common provider wrappers.
    for prefix in ["functions.", "function.", "tools.", "tool."] {
        if let Some(stripped) = name.strip_prefix(prefix) {
            name = stripped.to_string();
        }
    }
    if let Some(open) = name.find('(') {
        name.truncate(open);
    }
    if let Some((prefix, tail)) = name.rsplit_once(':')
        && matches!(
            prefix.trim().to_ascii_lowercase().as_str(),
            "functions" | "function" | "tools" | "tool"
        )
    {
        name = tail.to_string();
    }
    name.trim().to_string()
}

fn normalize(name: &str) -> String {
    name.chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn alias_target(normalized: &str) -> Option<&'static str> {
    const ALIASES: &[(&str, &str)] = &[
        ("read", "read_file"),
        ("readfile", "read_file"),
        ("readfiles", "read_file"),
        ("cat", "read_file"),
        ("view", "read_file"),
        ("open", "read_file"),
        ("write", "write_file"),
        ("writefile", "write_file"),
        ("createfile", "write_file"),
        ("newfile", "write_file"),
        ("save", "write_file"),
        ("edit", "edit_file"),
        ("editfile", "edit_file"),
        ("replace", "edit_file"),
        ("multiedit", "multi_edit"),
        ("multireplace", "multi_edit"),
        ("patch", "apply_patch"),
        ("applypatch", "apply_patch"),
        ("applydiff", "apply_patch"),
        ("ls", "list_dir"),
        ("list", "list_dir"),
        ("listdir", "list_dir"),
        ("listfiles", "list_dir"),
        ("dir", "list_dir"),
        ("bash", "run_shell"),
        ("shell", "run_shell"),
        ("exec", "run_shell"),
        ("execute", "run_shell"),
        ("run", "run_shell"),
        ("runshell", "run_shell"),
        ("terminal", "run_shell"),
        ("search", "grep"),
        ("ripgrep", "grep"),
        ("rg", "grep"),
        ("find", "glob"),
        ("findfiles", "glob"),
        ("test", "test_runner"),
        ("tests", "test_runner"),
        ("runtests", "test_runner"),
        ("testrunner", "test_runner"),
        ("todo", "todo_write"),
        ("todos", "todo_write"),
        ("todowrite", "todo_write"),
        ("todoread", "todo_read"),
        ("ask", "ask_user"),
        ("question", "ask_user"),
        ("askuser", "ask_user"),
        ("gitstatus", "git_status"),
        ("status", "git_status"),
        ("gitdiff", "git_diff"),
        ("diff", "git_diff"),
        ("gitlog", "git_log"),
        ("gitshow", "git_show"),
        ("gitblame", "git_blame"),
        ("gitcommit", "git_commit"),
        ("commit", "git_commit"),
        ("gitbranch", "git_branch"),
        ("gitpr", "git_pr"),
        ("webfetch", "web_fetch"),
        ("websearch", "web_search"),
        ("readmedia", "read_media"),
        ("media", "read_media"),
        ("subagent", "task"),
        ("skill", "skill"),
        ("lspdiagnostics", "lsp_diagnostics"),
        ("lspdefinition", "lsp_definition"),
        ("lspreferences", "lsp_references"),
    ];
    ALIASES
        .iter()
        .find(|(alias, _)| *alias == normalized)
        .map(|(_, target)| *target)
}

fn closest_names(normalized: &str, known_tools: &[&'static str]) -> Vec<String> {
    let mut scored: Vec<(usize, &'static str)> = known_tools
        .iter()
        .map(|name| (edit_distance(normalized, &normalize(name)), *name))
        .collect();
    scored.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(right.1)));
    scored
        .into_iter()
        .take(3)
        .map(|(_, name)| name.to_string())
        .collect()
}

fn unknown_tool_message(requested: &str, suggestions: &[String]) -> String {
    if suggestions.is_empty() {
        format!("unknown tool '{}'", requested.trim())
    } else {
        format!(
            "unknown tool '{}'; did you mean {}?",
            requested.trim(),
            suggestions.join(", ")
        )
    }
}

fn edit_distance(left: &str, right: &str) -> usize {
    if left == right {
        return 0;
    }
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    if left.is_empty() {
        return right.len();
    }
    if right.is_empty() {
        return left.len();
    }
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0usize; right.len() + 1];
    for (i, lch) in left.iter().enumerate() {
        current[0] = i + 1;
        for (j, rch) in right.iter().enumerate() {
            let cost = usize::from(lch != rch);
            current[j + 1] = (previous[j + 1] + 1)
                .min(current[j] + 1)
                .min(previous[j] + cost);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

fn similarity(left: &str, right: &str) -> f64 {
    let longest = left.chars().count().max(right.chars().count());
    if longest == 0 {
        return 1.0;
    }
    1.0 - edit_distance(left, right) as f64 / longest as f64
}

// ---------------------------------------------------------------------------
// JSON extraction and sanitizing
// ---------------------------------------------------------------------------

fn extract_json(raw: &str, notes: &mut Vec<String>) -> String {
    let trimmed = raw.trim().trim_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        push_note(notes, "treated empty arguments as {}".to_string());
        return "{}".to_string();
    }

    // A leading label such as `arguments:` or `json` before the object.
    let labelled = trimmed
        .strip_prefix("arguments:")
        .or_else(|| trimmed.strip_prefix("arguments ="))
        .or_else(|| trimmed.strip_prefix("json"))
        .or_else(|| trimmed.strip_prefix("JSON"));
    let candidate = labelled.map(str::trim).unwrap_or(trimmed);

    if candidate.starts_with('{') || candidate.starts_with('[') {
        return candidate.to_string();
    }
    // A JSON-encoded string containing the object (some runtimes double-encode).
    if candidate.starts_with('"') && candidate.ends_with('"') {
        return candidate.to_string();
    }

    if let Some((body, _language, _outside)) = first_fenced_block(candidate) {
        push_note(notes, "extracted JSON from a code fence".to_string());
        return body;
    }

    if let Some((slice, _)) = first_balanced(candidate) {
        push_note(notes, "extracted JSON from surrounding text".to_string());
        return slice.to_string();
    }

    candidate.to_string()
}

fn looks_like_json(text: &str) -> bool {
    let text = text.trim();
    text.starts_with('{') || text.starts_with('[')
}

fn parse_json_like(text: &str, notes: &mut Vec<String>) -> Result<Value, String> {
    let sanitized = sanitize(text, notes);
    serde_json::from_str(&sanitized).map_err(|error| {
        format!(
            "cannot parse JSON ({error}); received: {}",
            crate::util::text::one_line(text, 200)
        )
    })
}

fn sanitize(input: &str, notes: &mut Vec<String>) -> String {
    let normalized = normalize_typography(input, notes);
    let python = normalize_literals(&normalized, notes);
    let quotes = convert_single_quotes(&python, notes);
    let escapes = escape_string_controls(&quotes, notes);
    let keys = quote_bare_keys(&escapes, notes);
    let values = quote_bare_values(&keys, notes);
    remove_trailing_commas(&values, notes)
}

/// Escape raw control characters inside double-quoted strings and repair
/// unknown escapes (`\d` → `\\d`). Both are common in model-generated JSON.
fn escape_string_controls(input: &str, notes: &mut Vec<String>) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut output = String::with_capacity(input.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut changed = false;
    for ch in chars {
        if !in_string {
            if ch == '"' {
                in_string = true;
            }
            output.push(ch);
            continue;
        }
        if escaped {
            let valid = matches!(ch, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' | 'u');
            if !valid {
                output.push('\\');
                changed = true;
            }
            output.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' => {
                output.push(ch);
                escaped = true;
            }
            '"' => {
                in_string = false;
                output.push(ch);
            }
            '\n' => {
                output.push_str("\\n");
                changed = true;
            }
            '\r' => {
                output.push_str("\\r");
                changed = true;
            }
            '\t' => {
                output.push_str("\\t");
                changed = true;
            }
            ch if ch.is_control() => {
                output.push_str(&format!("\\u{:04x}", ch as u32));
                changed = true;
            }
            other => output.push(other),
        }
    }
    if changed {
        push_note(notes, "normalized string escapes".to_string());
    }
    output
}

fn normalize_typography(input: &str, notes: &mut Vec<String>) -> String {
    let mut output = String::with_capacity(input.len());
    let mut changed = false;
    for ch in input.chars() {
        match ch {
            '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{201f}' => {
                output.push('"');
                changed = true;
            }
            '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}' => {
                output.push('\'');
                changed = true;
            }
            '\u{00a0}' => {
                output.push(' ');
                changed = true;
            }
            other => output.push(other),
        }
    }
    if changed {
        push_note(notes, "normalized typographic quotes".to_string());
    }
    output
}

fn normalize_literals(input: &str, notes: &mut Vec<String>) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut output = String::with_capacity(input.len());
    let mut changed = false;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '"' {
            copy_string(&chars, &mut index, &mut output, '"');
            continue;
        }
        if ch == '\'' {
            copy_string(&chars, &mut index, &mut output, '\'');
            continue;
        }
        let rest: String = chars[index..chars.len().min(index + 5)].iter().collect();
        let replaced = if rest.starts_with("True") {
            Some("true")
        } else if rest.starts_with("False") {
            Some("false")
        } else if rest.starts_with("None") {
            Some("null")
        } else {
            None
        };
        if let Some(replacement) = replaced
            && word_boundary(&chars, index, replacement.len())
        {
            output.push_str(replacement);
            index += replacement.len();
            changed = true;
            continue;
        }
        output.push(ch);
        index += 1;
    }
    if changed {
        push_note(notes, "normalized Python literals".to_string());
    }
    output
}

fn word_boundary(chars: &[char], start: usize, len: usize) -> bool {
    let before = start
        .checked_sub(1)
        .and_then(|index| chars.get(index))
        .is_none_or(|ch| !is_word(*ch));
    let after = chars.get(start + len).is_none_or(|ch| !is_word(*ch));
    before && after
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Copy a quoted string starting at `index`, handling escapes.
fn copy_string(chars: &[char], index: &mut usize, output: &mut String, quote: char) {
    output.push(chars[*index]);
    *index += 1;
    while *index < chars.len() {
        let ch = chars[*index];
        if ch == '\\' {
            output.push(ch);
            *index += 1;
            if *index < chars.len() {
                output.push(chars[*index]);
                *index += 1;
            }
            continue;
        }
        output.push(ch);
        *index += 1;
        if ch == quote {
            break;
        }
    }
}

fn convert_single_quotes(input: &str, notes: &mut Vec<String>) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut output = String::with_capacity(input.len());
    let mut changed = false;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '"' {
            copy_string(&chars, &mut index, &mut output, '"');
            continue;
        }
        if ch != '\'' {
            output.push(ch);
            index += 1;
            continue;
        }
        // Convert a single-quoted string to a double-quoted one.
        changed = true;
        output.push('"');
        index += 1;
        while index < chars.len() {
            let inner = chars[index];
            if inner == '\\' {
                let escaped = chars.get(index + 1).copied();
                match escaped {
                    Some('\'') => output.push('\''),
                    Some('"') => output.push_str("\\\""),
                    Some('n') => output.push_str("\\n"),
                    Some('t') => output.push_str("\\t"),
                    Some('r') => output.push_str("\\r"),
                    Some('\\') => output.push_str("\\\\"),
                    Some(other) => {
                        output.push('\\');
                        output.push(other);
                    }
                    None => output.push('\\'),
                }
                index += 2;
                continue;
            }
            if inner == '"' {
                output.push_str("\\\"");
                index += 1;
                continue;
            }
            if inner == '\'' {
                output.push('"');
                index += 1;
                break;
            }
            if inner == '\n' {
                output.push_str("\\n");
            } else if inner == '\r' {
                output.push_str("\\r");
            } else if inner == '\t' {
                output.push_str("\\t");
            } else {
                output.push(inner);
            }
            index += 1;
        }
    }
    if changed {
        push_note(notes, "converted single-quoted strings".to_string());
    }
    output
}

fn quote_bare_keys(input: &str, notes: &mut Vec<String>) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut output = String::with_capacity(input.len());
    let mut changed = false;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '"' || ch == '\'' {
            copy_string(&chars, &mut index, &mut output, ch);
            continue;
        }
        if ch.is_alphabetic() || ch == '_' || ch == '$' {
            let start = index;
            while index < chars.len() && (is_word(chars[index]) || chars[index] == '-') {
                index += 1;
            }
            let token: String = chars[start..index].iter().collect();
            let mut lookahead = index;
            while lookahead < chars.len() && chars[lookahead].is_whitespace() {
                lookahead += 1;
            }
            let is_key = chars.get(lookahead) == Some(&':')
                && !matches!(token.as_str(), "true" | "false" | "null");
            if is_key {
                output.push('"');
                output.push_str(&token);
                output.push('"');
                changed = true;
            } else {
                output.extend(&chars[start..index]);
            }
            continue;
        }
        output.push(ch);
        index += 1;
    }
    if changed {
        push_note(notes, "quoted bare object keys".to_string());
    }
    output
}

fn quote_bare_values(input: &str, notes: &mut Vec<String>) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut output = String::with_capacity(input.len());
    let mut changed = false;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '"' || ch == '\'' {
            copy_string(&chars, &mut index, &mut output, ch);
            continue;
        }
        output.push(ch);
        index += 1;
        if ch != ':' {
            continue;
        }
        while index < chars.len() && chars[index].is_whitespace() {
            output.push(chars[index]);
            index += 1;
        }
        let Some(next) = chars.get(index).copied() else {
            break;
        };
        if matches!(next, '{' | '[' | '"' | '\'' | '-' | '0'..='9') {
            continue;
        }
        let literal: String = chars[index..chars.len().min(index + 5)].iter().collect();
        if literal.starts_with("true")
            || literal.starts_with("false")
            || literal.starts_with("null")
        {
            continue;
        }
        // Bare string value: read until a structural delimiter.
        let start = index;
        while index < chars.len() && !matches!(chars[index], ',' | '}' | ']') {
            index += 1;
        }
        let value = chars[start..index].iter().collect::<String>();
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        output.push('"');
        for value_ch in value.chars() {
            match value_ch {
                '"' => output.push_str("\\\""),
                '\\' => output.push_str("\\\\"),
                '\n' => output.push_str("\\n"),
                other => output.push(other),
            }
        }
        output.push('"');
        changed = true;
    }
    if changed {
        push_note(notes, "quoted bare string values".to_string());
    }
    output
}

fn remove_trailing_commas(input: &str, notes: &mut Vec<String>) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut output = String::with_capacity(input.len());
    let mut index = 0;
    let mut changed = false;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '"' || ch == '\'' {
            copy_string(&chars, &mut index, &mut output, ch);
            continue;
        }
        if ch == ',' {
            let mut lookahead = index + 1;
            while lookahead < chars.len() && chars[lookahead].is_whitespace() {
                lookahead += 1;
            }
            if matches!(chars.get(lookahead), Some('}') | Some(']')) {
                index += 1;
                changed = true;
                continue;
            }
        }
        output.push(ch);
        index += 1;
    }
    if changed {
        push_note(notes, "removed trailing comma(s)".to_string());
    }
    output
}

fn unwrap_arguments(object: &Map<String, Value>, schema: Option<&Value>) -> Option<Value> {
    let properties = schema
        .and_then(|schema| schema.get("properties"))
        .and_then(Value::as_object);
    if let Some(properties) = properties {
        for key in ["arguments", "parameters", "input", "args"] {
            if properties.contains_key(key) {
                return None;
            }
        }
        if object.len() == 1 {
            for key in ["arguments", "parameters", "input", "args"] {
                if let Some(inner @ Value::Object(_)) = object.get(key) {
                    return Some(inner.clone());
                }
            }
        }
    } else if object.len() == 1 {
        for key in ["arguments", "parameters", "input", "args"] {
            if let Some(inner @ Value::Object(_)) = object.get(key) {
                return Some(inner.clone());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Schema coercion
// ---------------------------------------------------------------------------

fn coerce(
    value: &mut Value,
    schema: &Value,
    notes: &mut Vec<String>,
    path: &str,
) -> Result<(), String> {
    let kind = schema.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "object" => coerce_object(value, schema, notes, path)?,
        "array" => coerce_array(value, schema, notes, path)?,
        "integer" => coerce_integer(value, notes, path)?,
        "number" => coerce_number(value, notes, path)?,
        "boolean" => coerce_boolean(value, notes, path)?,
        "string" => coerce_string(value, notes, path)?,
        _ => {}
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array)
        && let Value::String(current) = value
        && let Some(canonical) = values
            .iter()
            .filter_map(Value::as_str)
            .find(|candidate| normalize(candidate) == normalize(current))
        && canonical != current
    {
        *value = Value::String(canonical.to_string());
        push_note(notes, format!("normalized {path} to '{canonical}'"));
    }
    Ok(())
}

fn coerce_object(
    value: &mut Value,
    schema: &Value,
    notes: &mut Vec<String>,
    path: &str,
) -> Result<(), String> {
    if let Value::String(text) = value
        && text.trim().starts_with('{')
    {
        let mut inner_notes = Vec::new();
        if let Ok(parsed) = parse_json_like(text, &mut inner_notes) {
            *value = parsed;
            for note in inner_notes {
                push_note(notes, note);
            }
            push_note(
                notes,
                format!("decoded a JSON string for {}", display_path(path)),
            );
        }
    }
    let Value::Object(object) = value else {
        return Ok(());
    };
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Ok(());
    };
    let required: HashSet<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let strict = schema.get("additionalProperties").and_then(Value::as_bool) == Some(false);

    let original = std::mem::take(object);
    let mut result = Map::new();
    for (key, mut item) in original {
        let (target, alias_note) = resolve_key(&key, properties);
        if let Some(note) = alias_note {
            push_note(notes, note);
        }
        let Some(target) = target else {
            if strict {
                push_note(notes, format!("dropped unknown argument '{key}'"));
            } else {
                result.insert(key, item);
            }
            continue;
        };
        if result.contains_key(&target) && target != key {
            push_note(
                notes,
                format!("ignored duplicate argument '{key}' (already set as '{target}')"),
            );
            continue;
        }
        if target != key {
            push_note(notes, format!("mapped '{key}' to '{target}'"));
        }
        if let Some(property_schema) = properties.get(&target) {
            let child_path = join_path(path, &target);
            coerce(&mut item, property_schema, notes, &child_path)?;
        }
        result.insert(target, item);
    }

    for (name, property_schema) in properties {
        if result.contains_key(name) {
            continue;
        }
        if let Some(default) = property_schema.get("default") {
            // Tools apply their own defaults; mirroring the schema keeps the
            // call canonical without annotating an otherwise valid call.
            result.insert(name.clone(), default.clone());
        } else if required.contains(name.as_str()) {
            return Err(format!(
                "missing required argument '{}'",
                join_path(path, name)
            ));
        }
    }
    *object = result;
    Ok(())
}

fn coerce_array(
    value: &mut Value,
    schema: &Value,
    notes: &mut Vec<String>,
    path: &str,
) -> Result<(), String> {
    if let Value::String(text) = value
        && text.trim().starts_with('[')
    {
        let mut inner_notes = Vec::new();
        if let Ok(parsed) = parse_json_like(text, &mut inner_notes) {
            *value = parsed;
            for note in inner_notes {
                push_note(notes, note);
            }
        }
    }
    if !value.is_array() {
        let single = value.clone();
        *value = Value::Array(vec![single]);
        push_note(notes, format!("wrapped a single value for {path}"));
    }
    let Some(items) = schema.get("items") else {
        return Ok(());
    };
    if let Value::Array(array) = value {
        for (index, item) in array.iter_mut().enumerate() {
            coerce(
                item,
                items,
                notes,
                &format!("{}[{index}]", display_path(path)),
            )?;
        }
    }
    Ok(())
}

fn coerce_integer(value: &mut Value, notes: &mut Vec<String>, path: &str) -> Result<(), String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if let Ok(number) = trimmed.parse::<i64>() {
                *value = json!(number);
                push_note(notes, format!("coerced {path} from string to integer"));
            } else if let Ok(number) = trimmed.parse::<f64>()
                && number.fract() == 0.0
                && number.is_finite()
                && number >= i64::MIN as f64
                && number <= i64::MAX as f64
            {
                *value = json!(number as i64);
                push_note(notes, format!("coerced {path} from string to integer"));
            }
        }
        Value::Number(number) if number.is_f64() => {
            if let Some(float) = number.as_f64()
                && float.fract() == 0.0
                && float.is_finite()
                && float >= i64::MIN as f64
                && float <= i64::MAX as f64
            {
                *value = json!(float as i64);
                push_note(notes, format!("coerced {path} from float to integer"));
            }
        }
        _ => {}
    }
    Ok(())
}

fn coerce_number(value: &mut Value, notes: &mut Vec<String>, path: &str) -> Result<(), String> {
    if let Value::String(text) = value
        && let Ok(number) = text.trim().parse::<f64>()
        && number.is_finite()
    {
        *value = json!(number);
        push_note(notes, format!("coerced {path} from string to number"));
    }
    Ok(())
}

fn coerce_boolean(value: &mut Value, notes: &mut Vec<String>, path: &str) -> Result<(), String> {
    match value {
        Value::String(text) => {
            let normalized = text.trim().to_ascii_lowercase();
            let parsed = match normalized.as_str() {
                "true" | "yes" | "y" | "on" | "1" => Some(true),
                "false" | "no" | "n" | "off" | "0" => Some(false),
                _ => None,
            };
            if let Some(parsed) = parsed {
                *value = Value::Bool(parsed);
                push_note(notes, format!("coerced {path} from string to boolean"));
            }
        }
        Value::Number(number) => {
            if let Some(number) = number.as_i64() {
                *value = Value::Bool(number != 0);
                push_note(notes, format!("coerced {path} from number to boolean"));
            }
        }
        _ => {}
    }
    Ok(())
}

fn coerce_string(value: &mut Value, notes: &mut Vec<String>, path: &str) -> Result<(), String> {
    match value {
        Value::Number(number) => {
            *value = Value::String(number.to_string());
            push_note(notes, format!("coerced {path} from number to string"));
        }
        Value::Bool(boolean) => {
            *value = Value::String(boolean.to_string());
            push_note(notes, format!("coerced {path} from boolean to string"));
        }
        _ => {}
    }
    Ok(())
}

fn resolve_key(key: &str, properties: &Map<String, Value>) -> (Option<String>, Option<String>) {
    if properties.contains_key(key) {
        return (Some(key.to_string()), None);
    }
    let normalized = normalize(key);
    if let Some(candidate) = properties.keys().find(|name| normalize(name) == normalized) {
        return (Some(candidate.clone()), None);
    }
    if let Some(target) = key_alias(&normalized)
        && properties.contains_key(target)
    {
        return (
            Some(target.to_string()),
            Some(format!("mapped '{key}' to '{target}'")),
        );
    }
    // Last resort: a very close spelling of an existing property.
    let closest = properties
        .keys()
        .map(|name| (name, similarity(&normalized, &normalize(name))))
        .filter(|(_, score)| *score >= 0.82)
        .max_by(|left, right| left.1.total_cmp(&right.1));
    if let Some((name, _)) = closest {
        return (
            Some(name.clone()),
            Some(format!("mapped '{key}' to '{name}'")),
        );
    }
    (None, None)
}

fn key_alias(normalized: &str) -> Option<&'static str> {
    const ALIASES: &[(&str, &str)] = &[
        ("filepath", "path"),
        ("filename", "path"),
        ("file", "path"),
        ("pathname", "path"),
        ("filelocation", "path"),
        ("contents", "content"),
        ("filecontent", "content"),
        ("text", "content"),
        ("body", "content"),
        ("data", "content"),
        ("oldtext", "old_string"),
        ("oldstr", "old_string"),
        ("old", "old_string"),
        ("search", "old_string"),
        ("original", "old_string"),
        ("newtext", "new_string"),
        ("newstr", "new_string"),
        ("new", "new_string"),
        ("replacement", "new_string"),
        ("replace", "new_string"),
        ("cmd", "command"),
        ("commandline", "command"),
        ("shellcommand", "command"),
        ("query", "pattern"),
        ("regex", "pattern"),
        ("searchterm", "pattern"),
        ("start", "offset"),
        ("startline", "offset"),
        ("linestart", "offset"),
        ("from", "offset"),
        ("end", "limit"),
        ("endline", "limit"),
        ("lineend", "limit"),
        ("maxlines", "limit"),
        ("count", "limit"),
        ("timeout", "timeout_secs"),
        ("timeoutseconds", "timeout_secs"),
        ("changes", "edits"),
        ("replacements", "edits"),
        ("diff", "patch"),
        ("unifieddiff", "patch"),
        ("workingdirectory", "cwd"),
        ("directory", "path"),
        ("folder", "path"),
        ("level", "mode"),
    ];
    ALIASES
        .iter()
        .find(|(alias, _)| *alias == normalized)
        .map(|(_, target)| *target)
}

fn schema_hint(name: &str, schema: Option<&Value>) -> String {
    let Some(properties) = schema
        .and_then(|schema| schema.get("properties"))
        .and_then(Value::as_object)
    else {
        return format!("call {name} with a single JSON object as arguments");
    };
    let required: HashSet<&str> = schema
        .and_then(|schema| schema.get("required"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut parts = Vec::new();
    for (property, spec) in properties {
        let kind = spec.get("type").and_then(Value::as_str).unwrap_or("any");
        let marker = if required.contains(property.as_str()) {
            " (required)"
        } else {
            ""
        };
        let enum_values = spec
            .get("enum")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|value| format!("\"{value}\""))
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .filter(|values| !values.is_empty())
            .map(|values| format!(" one of {values}"))
            .unwrap_or_default();
        parts.push(format!("\"{property}\": {kind}{enum_values}{marker}"));
        if parts.len() >= 8 {
            break;
        }
    }
    format!("{} expects {{{}}}", name, parts.join(", "))
}

fn join_path(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}.{name}")
    }
}

fn display_path(path: &str) -> &str {
    if path.is_empty() { "arguments" } else { path }
}

fn push_note(notes: &mut Vec<String>, note: String) {
    if !notes.contains(&note) {
        notes.push(note);
    }
}

// ---------------------------------------------------------------------------
// Content extraction helpers
// ---------------------------------------------------------------------------

fn parse_envelope(text: &str) -> Option<(String, String)> {
    let trimmed = text.trim();
    let mut value = serde_json::from_str::<Value>(trimmed).ok().or_else(|| {
        let mut notes = Vec::new();
        let sanitized = sanitize(trimmed, &mut notes);
        serde_json::from_str::<Value>(&sanitized).ok()
    })?;
    if let Value::Array(array) = &value {
        value = array.first()?.clone();
    }
    let Value::Object(object) = &value else {
        return None;
    };

    // OpenAI-style wrapper in text: {"tool_calls":[{...}]}
    if let Some(calls) = object.get("tool_calls").and_then(Value::as_array)
        && let Some(first) = calls.first()
        && let Some(parsed) = envelope_from_object(first.as_object()?)
    {
        return Some(parsed);
    }
    envelope_from_object(object)
}

fn envelope_from_object(object: &Map<String, Value>) -> Option<(String, String)> {
    // Reject arbitrary JSON answers: only tool-call-shaped keys are allowed.
    let allowed = [
        "name",
        "tool",
        "function",
        "type",
        "arguments",
        "parameters",
        "input",
        "args",
        "id",
    ];
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return None;
    }
    if let Some(function) = object.get("function").and_then(Value::as_object) {
        let name = function.get("name").and_then(Value::as_str)?;
        let arguments = function
            .get("arguments")
            .or_else(|| function.get("parameters"))
            .or_else(|| function.get("input"))?;
        if !usable_argument_text(arguments) {
            return None;
        }
        return Some((name.to_string(), arguments_text(arguments)));
    }
    let name = object
        .get("name")
        .or_else(|| object.get("tool"))
        .or_else(|| object.get("function"))
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if !plausible_tool_name(&name) {
        return None;
    }
    let arguments = object
        .get("arguments")
        .or_else(|| object.get("parameters"))
        .or_else(|| object.get("input"))
        .or_else(|| object.get("args"))?;
    if !usable_argument_text(arguments) {
        return None;
    }
    Some((name, arguments_text(arguments)))
}

/// Tool arguments must be an object/array or a string containing one. This
/// keeps ordinary JSON answers like `{"name":"Alice","arguments":"hi"}` from
/// being mistaken for tool calls.
fn usable_argument_text(value: &Value) -> bool {
    match value {
        Value::Object(_) | Value::Array(_) => true,
        Value::String(text) => looks_like_json(text),
        _ => false,
    }
}

fn plausible_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        && !name.chars().all(|ch| ch.is_ascii_digit())
}

fn arguments_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn tidy_remainder(text: &str) -> String {
    let text = text.trim();
    let text = text.trim_matches(|ch: char| ch == ':' || ch == '-' || ch == '`');
    text.trim().to_string()
}

/// Balanced `{...}` or `[...]` starting at the first opening bracket.
fn first_balanced(text: &str) -> Option<(&str, usize)> {
    let start = text.find(['{', '['])?;
    let open = text.as_bytes()[start] as char;
    let close = if open == '{' { '}' } else { ']' };
    let mut depth = 0usize;
    let mut in_string = false;
    let mut quote = '"';
    let mut escaped = false;
    for (offset, ch) in text[start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == quote {
                in_string = false;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            in_string = true;
            quote = ch;
            continue;
        }
        if ch == open {
            depth += 1;
        } else if ch == close {
            depth -= 1;
            if depth == 0 {
                let end = start + offset + ch.len_utf8();
                return Some((&text[start..end], end));
            }
        }
    }
    None
}

/// The first fenced code block, its language, and the text outside it.
fn first_fenced_block(text: &str) -> Option<(String, String, String)> {
    let start = text.find("```")?;
    let after = start + 3;
    let line_end = text[after..].find('\n').map(|offset| after + offset)?;
    let language = text[after..line_end].trim().to_string();
    let body_start = line_end + 1;
    let close = text[body_start..]
        .find("```")
        .map(|offset| body_start + offset)?;
    let body = text[body_start..close].to_string();
    let mut outside = String::new();
    outside.push_str(text[..start].trim());
    outside.push(' ');
    outside.push_str(text[close + 3..].trim());
    Some((body, language, outside.trim().to_string()))
}

fn single_fenced_block(text: &str) -> Option<(String, String)> {
    let (body, _language, outside) = first_fenced_block(text)?;
    Some((body, outside))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KNOWN: &[&str] = &[
        "read_file",
        "write_file",
        "edit_file",
        "apply_patch",
        "list_dir",
        "grep",
        "glob",
        "run_shell",
        "todo_write",
        "test_runner",
    ];

    fn read_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "offset": {"type": "integer"},
                "limit": {"type": "integer"}
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    fn write_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "content": {"type": "string"},
                "create_dirs": {"type": "boolean", "default": true}
            },
            "required": ["path", "content"],
            "additionalProperties": false
        })
    }

    fn grep_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string"},
                "path": {"type": "string"},
                "mode": {"type": "string", "enum": ["content", "files", "count"]},
                "context": {"type": "integer"}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }

    fn glob_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string"},
                "exclude": {"type": "array", "items": {"type": "string"}},
                "hidden": {"type": "boolean"}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }

    fn shell_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "cwd": {"type": "string"},
                "timeout_secs": {"type": "integer"},
                "description": {"type": "string"}
            },
            "required": ["command"],
            "additionalProperties": false
        })
    }

    fn schema_for(name: &str) -> Option<Value> {
        match name {
            "read_file" => Some(read_schema()),
            "write_file" => Some(write_schema()),
            "grep" | "edit_file" => Some(grep_schema()),
            "glob" => Some(glob_schema()),
            "run_shell" => Some(shell_schema()),
            "apply_patch" => Some(json!({
                "type": "object",
                "properties": {"patch": {"type": "string"}},
                "required": ["patch"],
                "additionalProperties": false
            })),
            "todo_write" => Some(json!({
                "type": "object",
                "properties": {"todos": {"type": "array"}},
                "required": ["todos"],
                "additionalProperties": false
            })),
            "test_runner" => Some(json!({
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "additionalProperties": false
            })),
            "list_dir" => Some(json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "additionalProperties": false
            })),
            _ => None,
        }
    }

    fn repair(name: &str, raw: &str) -> Result<RepairedCall, RepairFailure> {
        repair_tool_call(name, raw, KNOWN, schema_for)
    }

    #[test]
    fn valid_calls_are_left_alone() {
        let call = repair(
            "read_file",
            r#"{"path":"src/main.rs","offset":10,"limit":20}"#,
        )
        .unwrap();
        assert_eq!(call.name, "read_file");
        assert!(call.notes.is_empty(), "{:?}", call.notes);
        assert_eq!(call.arguments["offset"], 10);
    }

    #[test]
    fn extracts_json_from_a_code_fence() {
        let call = repair(
            "read_file",
            "Sure:\n```json\n{\"path\": \"src/lib.rs\"}\n```\n",
        )
        .unwrap();
        assert_eq!(call.arguments["path"], "src/lib.rs");
        assert!(call.notes.iter().any(|note| note.contains("code fence")));
    }

    #[test]
    fn extracts_json_from_prose() {
        let call = repair(
            "read_file",
            "I will inspect it now: {\"path\": \"Cargo.toml\"} — done.",
        )
        .unwrap();
        assert_eq!(call.arguments["path"], "Cargo.toml");
        assert!(
            call.notes
                .iter()
                .any(|note| note.contains("surrounding text"))
        );
    }

    #[test]
    fn converts_single_quoted_strings() {
        let call = repair("read_file", "{'path': 'src/main.rs'}").unwrap();
        assert_eq!(call.arguments["path"], "src/main.rs");
        assert!(call.notes.iter().any(|note| note.contains("single-quoted")));
    }

    #[test]
    fn keeps_apostrophes_inside_single_quoted_content() {
        let call = repair(
            "write_file",
            "{'path': 'notes.txt', 'content': \"don't panic\"}",
        )
        .unwrap();
        assert_eq!(call.arguments["content"], "don't panic");
    }

    #[test]
    fn removes_trailing_commas() {
        let call = repair("read_file", "{\"path\": \"a.rs\",}").unwrap();
        assert_eq!(call.arguments["path"], "a.rs");
        assert!(
            call.notes
                .iter()
                .any(|note| note.contains("trailing comma"))
        );
    }

    #[test]
    fn quotes_bare_keys() {
        let call = repair("read_file", "{path: \"src/main.rs\"}").unwrap();
        assert_eq!(call.arguments["path"], "src/main.rs");
        assert!(
            call.notes
                .iter()
                .any(|note| note.contains("bare object keys"))
        );
    }

    #[test]
    fn quotes_bare_values() {
        let call = repair("read_file", "{path: src/main.rs}").unwrap();
        assert_eq!(call.arguments["path"], "src/main.rs");
        assert!(
            call.notes
                .iter()
                .any(|note| note.contains("bare string values"))
        );
    }

    #[test]
    fn normalizes_python_literals() {
        let call = repair(
            "write_file",
            "{'path': 'a.txt', 'content': 'x', 'create_dirs': False}",
        )
        .unwrap();
        assert_eq!(call.arguments["create_dirs"], false);
    }

    #[test]
    fn normalizes_smart_quotes() {
        let call = repair("read_file", "{\u{201c}path\u{201d}: \u{201c}a.rs\u{201d}}").unwrap();
        assert_eq!(call.arguments["path"], "a.rs");
    }

    #[test]
    fn unwraps_a_json_string() {
        let call = repair("read_file", "\"{\\\"path\\\": \\\"a.rs\\\"}\"").unwrap();
        assert_eq!(call.arguments["path"], "a.rs");
        assert!(call.notes.iter().any(|note| note.contains("JSON string")));
    }

    #[test]
    fn unwraps_a_nested_arguments_object() {
        let call = repair("read_file", r#"{"arguments": {"path": "a.rs"}}"#).unwrap();
        assert_eq!(call.arguments["path"], "a.rs");
        assert!(
            call.notes
                .iter()
                .any(|note| note.contains("nested arguments"))
        );
    }

    #[test]
    fn resolves_shorthand_names() {
        let call = repair("read", r#"{"path":"a.rs"}"#).unwrap();
        assert_eq!(call.name, "read_file");
        assert!(call.notes.iter().any(|note| note.contains("mapped tool")));
    }

    #[test]
    fn resolves_shell_shorthand_names() {
        let call = repair("bash", r#"{"cmd":"echo hi"}"#).unwrap();
        assert_eq!(call.name, "run_shell");
        assert_eq!(call.arguments["command"], "echo hi");
    }

    #[test]
    fn strips_provider_function_prefixes() {
        let call = repair("functions.read_file", r#"{"path":"a"}"#).unwrap();
        assert_eq!(call.name, "read_file");
    }

    #[test]
    fn normalizes_case_and_separators() {
        let call = repair("Read-File", r#"{"path":"a"}"#).unwrap();
        assert_eq!(call.name, "read_file");
    }

    #[test]
    fn corrects_close_typos() {
        let call = repair("raed_file", r#"{"path":"a"}"#).unwrap();
        assert_eq!(call.name, "read_file");
        assert!(call.notes.iter().any(|note| note.contains("corrected")));
    }

    #[test]
    fn unknown_tools_get_three_suggestions() {
        let failure = repair("make_coffee", "{}").unwrap_err();
        assert!(failure.message.contains("unknown tool"));
        assert!(failure.message.contains("did you mean"));
        let suggestions = failure
            .message
            .split("did you mean ")
            .nth(1)
            .unwrap_or_default()
            .trim_end_matches('?')
            .split(", ")
            .count();
        assert_eq!(suggestions, 3);
    }

    #[test]
    fn aliases_common_argument_keys() {
        let call = repair(
            "read_file",
            r#"{"file_path":"a.rs","start_line":5,"max_lines":20}"#,
        )
        .unwrap();
        assert_eq!(call.arguments["path"], "a.rs");
        assert_eq!(call.arguments["offset"], 5);
        assert_eq!(call.arguments["limit"], 20);
    }

    #[test]
    fn aliases_content_keys() {
        let call = repair(
            "write_file",
            r#"{"path":"a.txt","contents":"hello","create_dirs":"false"}"#,
        )
        .unwrap();
        assert_eq!(call.arguments["content"], "hello");
        assert_eq!(call.arguments["create_dirs"], false);
    }

    #[test]
    fn aliases_command_keys() {
        let call = repair("run_shell", r#"{"command_line":"ls -la"}"#).unwrap();
        assert_eq!(call.arguments["command"], "ls -la");
    }

    #[test]
    fn coerces_string_integers() {
        let call = repair("read_file", r#"{"path":"a","offset":"12"}"#).unwrap();
        assert_eq!(call.arguments["offset"], 12);
        assert!(call.notes.iter().any(|note| note.contains("integer")));
    }

    #[test]
    fn coerces_string_booleans() {
        let call = repair("glob", r#"{"pattern":"*.rs","hidden":"yes"}"#).unwrap();
        assert_eq!(call.arguments["hidden"], true);
    }

    #[test]
    fn wraps_scalar_arrays() {
        let call = repair("glob", r#"{"pattern":"*.rs","exclude":"target"}"#).unwrap();
        assert_eq!(call.arguments["exclude"], json!(["target"]));
        assert!(call.notes.iter().any(|note| note.contains("wrapped")));
    }

    #[test]
    fn applies_schema_defaults_silently() {
        let call = repair("write_file", r#"{"path":"a.txt","content":"hello"}"#).unwrap();
        assert_eq!(call.arguments["create_dirs"], true);
        assert!(call.notes.is_empty(), "{:?}", call.notes);
    }

    #[test]
    fn drops_unknown_arguments_for_strict_schemas() {
        let call = repair(
            "write_file",
            r#"{"path":"a.txt","content":"x","pyramid":true}"#,
        )
        .unwrap();
        assert!(call.arguments.get("pyramid").is_none());
        assert!(
            call.notes
                .iter()
                .any(|note| note.contains("unknown argument"))
        );
    }

    #[test]
    fn escapes_raw_newlines_in_strings() {
        let call = repair(
            "write_file",
            "{\"path\":\"a.txt\",\"content\":\"line1\nline2\"}",
        )
        .unwrap();
        assert_eq!(call.arguments["content"], "line1\nline2");
        assert!(
            call.notes
                .iter()
                .any(|note| note.contains("string escapes"))
        );
    }

    #[test]
    fn repairs_unknown_string_escapes() {
        let call = repair("read_file", r#"{"path":"a\d"}"#).unwrap();
        assert_eq!(call.arguments["path"], r"a\d");
    }

    #[test]
    fn normalizes_camel_case_keys() {
        let call = repair(
            "write_file",
            r#"{"filePath":"a.txt","content":"x","createDirs":true}"#,
        )
        .unwrap();
        assert_eq!(call.arguments["path"], "a.txt");
        assert_eq!(call.arguments["content"], "x");
    }

    #[test]
    fn missing_required_arguments_fail_with_a_hint() {
        let failure = repair("read_file", r#"{"offset":2}"#).unwrap_err();
        assert!(failure.message.contains("missing required argument 'path'"));
        assert!(failure.message.contains("\"path\": string"));
    }

    #[test]
    fn non_object_arguments_fail() {
        let failure = repair("read_file", "[1,2,3]").unwrap_err();
        assert!(failure.message.contains("must be a JSON object"));
    }

    #[test]
    fn empty_arguments_become_an_empty_object() {
        let call = repair("test_runner", "").unwrap();
        assert_eq!(call.arguments, json!({}));
    }

    #[test]
    fn normalizes_enum_values() {
        let call = repair("grep", r#"{"pattern":"x","mode":"Files"}"#).unwrap();
        assert_eq!(call.arguments["mode"], "files");
    }

    #[test]
    fn recovers_a_tagged_content_call() {
        let content =
            "<tool_call>{\"name\":\"read_file\",\"arguments\":{\"path\":\"a.rs\"}}</tool_call>";
        let call = parse_content_tool_call(content).unwrap();
        assert_eq!(call.name, "read_file");
        assert_eq!(call.arguments, r#"{"path":"a.rs"}"#);
        assert!(call.remainder.is_empty());
    }

    #[test]
    fn recovers_a_python_tag_call() {
        let content = "<|python_tag|>{\"name\": \"run_shell\", \"arguments\": \"{\\\"command\\\":\\\"ls\\\"}\"}";
        let call = parse_content_tool_call(content).unwrap();
        assert_eq!(call.name, "run_shell");
        assert_eq!(call.arguments, r#"{"command":"ls"}"#);
    }

    #[test]
    fn recovers_a_fenced_content_call() {
        let content = "```json\n{\"name\":\"read_file\",\"parameters\":{\"path\":\"a.rs\"}}\n```";
        let call = parse_content_tool_call(content).unwrap();
        assert_eq!(call.name, "read_file");
    }

    #[test]
    fn recovers_a_bare_content_call() {
        let content = "{\"tool\":\"grep\",\"arguments\":{\"pattern\":\"needle\"}}";
        let call = parse_content_tool_call(content).unwrap();
        assert_eq!(call.name, "grep");
    }

    #[test]
    fn recovers_an_openai_style_content_wrapper() {
        let content = r#"{"tool_calls":[{"type":"function","function":{"name":"read_file","arguments":"{\"path\":\"a\"}"}}]}"#;
        let call = parse_content_tool_call(content).unwrap();
        assert_eq!(call.name, "read_file");
    }

    #[test]
    fn recovers_a_function_tag() {
        let content = r#"<function=read_file>{"path":"a.rs"}</function>"#;
        let call = parse_content_tool_call(content).unwrap();
        assert_eq!(call.name, "read_file");
        assert_eq!(call.arguments, r#"{"path":"a.rs"}"#);
    }

    #[test]
    fn keeps_surrounding_prose_as_the_remainder() {
        let content = "Let me check.\n<tool_call>{\"name\":\"read_file\",\"arguments\":{\"path\":\"a\"}}</tool_call>\nThen I will edit.";
        let call = parse_content_tool_call(content).unwrap();
        assert_eq!(call.name, "read_file");
        assert!(call.remainder.contains("Let me check"));
        assert!(call.remainder.contains("Then I will edit"));
    }

    #[test]
    fn malformed_function_tags_are_ignored() {
        assert!(parse_content_tool_call("<function>{}").is_none());
    }

    #[test]
    fn ordinary_json_answers_are_not_tool_calls() {
        assert!(parse_content_tool_call(r#"{"name":"Alice","age":30}"#).is_none());
        assert!(parse_content_tool_call(r#"{"name":"Alice","arguments":"hi"}"#).is_none());
        assert!(
            parse_content_tool_call("The config looks like {\"name\":\"x\",\"age\":1}.").is_none()
        );
    }
}
