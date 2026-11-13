//! Search tools: `grep` (ripgrep when present, built-in fallback) and `glob`.

use super::{
    Tool, ToolContext, ToolOutput, optional_bool, optional_str, optional_usize, required_str,
    schema_object,
};
use crate::util::path::display_path;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncReadExt};
use tokio::process::Command;

const MAX_LINE_CHARS: usize = 400;
const MAX_FALLBACK_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Output mode for grep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrepMode {
    Content,
    Files,
    Count,
}

fn parse_mode(raw: &str) -> Result<GrepMode> {
    match raw {
        "content" => Ok(GrepMode::Content),
        "files" => Ok(GrepMode::Files),
        "count" => Ok(GrepMode::Count),
        other => bail!("mode must be content, files, or count (got '{other}')"),
    }
}

/// Format one grep output line: `path:n:col:text` for matches,
/// `path-n:text` for context lines.
fn grep_line(
    display: &str,
    number: u64,
    column: Option<usize>,
    text: &str,
    is_match: bool,
) -> String {
    let separator = if is_match { ':' } else { '-' };
    match column {
        Some(column) => format!(
            "{display}{separator}{number}:{column}:{}",
            truncate_line(text)
        ),
        None => format!("{display}{separator}{number}:{}", truncate_line(text)),
    }
}

fn truncate_line(line: &str) -> String {
    let trimmed = line.trim_end();
    if trimmed.chars().count() <= MAX_LINE_CHARS {
        trimmed.to_string()
    } else {
        let cut: String = trimmed.chars().take(MAX_LINE_CHARS).collect();
        format!("{cut}...")
    }
}

// ---------------------------------------------------------------------------
// grep options
// ---------------------------------------------------------------------------

struct GrepOptions {
    pattern: String,
    base: PathBuf,
    cwd: PathBuf,
    include: Option<(String, GlobMatcher)>,
    excludes: Vec<(String, GlobMatcher)>,
    types: Vec<String>,
    case_sensitive: bool,
    fixed_strings: bool,
    multiline: bool,
    max_results: usize,
    max_per_file: Option<usize>,
    context_before: usize,
    context_after: usize,
    mode: GrepMode,
}

impl GrepOptions {
    fn has_context(&self) -> bool {
        self.context_before > 0 || self.context_after > 0
    }
}

#[derive(Default)]
pub struct Grep;

#[async_trait]
impl Tool for Grep {
    fn name(&self) -> &'static str {
        "grep"
    }

    fn description(&self) -> &'static str {
        "Search file contents with a regular expression (or fixed string). Respects .gitignore, \
         skips binaries, and returns 'path:line:column:text' matches. Supports context lines \
         (context_before/context_after/context), mode=files|count, a type filter (e.g. 'rust'), \
         exclude globs, multiline patterns, and a per-file match cap. Locate code before reading."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "pattern": {"type": "string", "description": "Regular expression, or literal text when fixed_strings=true."},
                "path": {"type": "string", "description": "File or directory to search. Defaults to the workspace root."},
                "glob": {"type": "string", "description": "Only search files matching this glob, e.g. '**/*.rs' or '*.toml'."},
                "case_sensitive": {"type": "boolean", "description": "Default true."},
                "fixed_strings": {"type": "boolean", "description": "Treat pattern as literal text. Default false."},
                "mode": {
                    "type": "string",
                    "enum": ["content", "files", "count"],
                    "description": "Return matching lines (default), matching file paths, or per-file match counts."
                },
                "context": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 20,
                    "description": "Context lines before AND after each match. Shorthand for both context_before and context_after."
                },
                "context_before": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 20,
                    "description": "Context lines before each match."
                },
                "context_after": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 20,
                    "description": "Context lines after each match."
                },
                "type": {
                    "type": "string",
                    "description": "Comma-separated file types/extensions to search, e.g. 'rust' or 'rs,py'."
                },
                "exclude": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Glob patterns to skip, e.g. 'target/**' or '*.lock'."
                },
                "multiline": {
                    "type": "boolean",
                    "description": "Allow the pattern to match across line boundaries. Default false."
                },
                "max_per_file": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 1000,
                    "description": "Maximum matches to return per file."
                },
                "max_results": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 5000,
                    "description": "Maximum matches to return overall. Default 100."
                }
            }),
            &["pattern"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let pattern = required_str(&args, "pattern")?.to_string();
        if pattern.is_empty() {
            bail!("pattern must not be empty");
        }
        let base = match optional_str(&args, "path").filter(|input| !input.trim().is_empty()) {
            Some(input) => ctx.resolve(input)?,
            None => ctx.cwd.clone(),
        };
        if !base.exists() {
            bail!("{} does not exist", ctx.display(&base));
        }
        let glob_source = optional_str(&args, "glob")
            .filter(|glob| !glob.trim().is_empty())
            .map(str::to_string);
        let case_sensitive = optional_bool(&args, "case_sensitive", true)?;
        let fixed_strings = optional_bool(&args, "fixed_strings", false)?;
        let multiline = optional_bool(&args, "multiline", false)?;
        let max_results = optional_usize(&args, "max_results")?
            .unwrap_or(100)
            .clamp(1, 5_000);
        let max_per_file =
            optional_usize(&args, "max_per_file")?.map(|value| value.clamp(1, 1_000));
        let (context_before, context_after) = resolve_context(&args)?;
        let types = parse_types(args.get("type"))?;
        let excludes = parse_globs(&args, "exclude")?;
        let mode = parse_mode(optional_str(&args, "mode").unwrap_or("content"))?;

        let include = match &glob_source {
            Some(glob) => Some((glob.clone(), build_matcher_glob(glob)?)),
            None => None,
        };

        let options = GrepOptions {
            pattern: pattern.clone(),
            base,
            cwd: ctx.cwd.clone(),
            include,
            excludes: build_glob_set(&excludes, "exclude")?,
            types,
            case_sensitive,
            fixed_strings,
            multiline,
            max_results,
            max_per_file,
            context_before,
            context_after,
            mode,
        };

        // Prefer ripgrep for speed and .gitignore fidelity.
        match search_with_rg(&options).await {
            Ok(Some(text)) => return Ok(ToolOutput::text(text)),
            Ok(None) => {}
            Err(err) => return Err(err),
        }

        let text = tokio::task::spawn_blocking(move || fallback_grep(options))
            .await
            .context("grep worker failed")??;
        Ok(ToolOutput::text(text))
    }
}

fn resolve_context(args: &Value) -> Result<(usize, usize)> {
    let both = optional_usize(args, "context")?.map(|value| value.clamp(0, 20));
    let before = optional_usize(args, "context_before")?
        .map(|value| value.clamp(0, 20))
        .or(both)
        .unwrap_or(0);
    let after = optional_usize(args, "context_after")?
        .map(|value| value.clamp(0, 20))
        .or(both)
        .unwrap_or(0);
    Ok((before, after))
}

/// Type names pass to ripgrep as-is ("rust" is a valid type id); the fallback
/// walker maps them to file extensions.
fn parse_types(value: Option<&Value>) -> Result<Vec<String>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(raw) = value.as_str() else {
        bail!("argument 'type' must be a string");
    };
    Ok(raw
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect())
}

fn parse_globs(args: &Value, key: &str) -> Result<Vec<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(single)) => Ok(vec![single.clone()]),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .with_context(|| format!("{key} entries must be strings"))
            })
            .collect(),
        Some(other) => bail!("argument '{key}' must be a string or array of strings, got {other}"),
    }
}

fn build_matcher_glob(pattern: &str) -> Result<GlobMatcher> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .backslash_escape(false)
        .build()
        .with_context(|| format!("invalid glob pattern '{pattern}'"))
        .map(|glob| glob.compile_matcher())
}

fn build_glob_set(patterns: &[String], what: &str) -> Result<Vec<(String, GlobMatcher)>> {
    patterns
        .iter()
        .map(|pattern| {
            let matcher = GlobBuilder::new(pattern)
                .backslash_escape(false)
                .build()
                .with_context(|| format!("invalid {what} glob '{pattern}'"))
                .map(|glob| glob.compile_matcher())?;
            Ok((pattern.clone(), matcher))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// ripgrep path
// ---------------------------------------------------------------------------

async fn search_with_rg(options: &GrepOptions) -> Result<Option<String>> {
    let mut command = Command::new("rg");
    command
        .arg("--color")
        .arg("never")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    // --json for content mode (unambiguous path/line fields); plain output for
    // files mode (one path per line) and count mode (one "path:count" line).
    let use_json = options.mode == GrepMode::Content;
    if use_json {
        command.arg("--json");
        if let Some(limit) = options.max_per_file {
            command.arg("--max-count").arg(limit.to_string());
        }
        if options.context_before > 0 {
            command
                .arg("--before-context")
                .arg(options.context_before.to_string());
        }
        if options.context_after > 0 {
            command
                .arg("--after-context")
                .arg(options.context_after.to_string());
        }
    } else if options.mode == GrepMode::Files {
        command.arg("--files-with-matches");
    } else {
        command.arg("--count");
    }

    if !options.case_sensitive {
        command.arg("--ignore-case");
    }
    if options.fixed_strings {
        command.arg("--fixed-strings");
    }
    if options.multiline {
        command.arg("--multiline");
    }
    if let Some((pattern, _)) = &options.include {
        command.arg("--glob").arg(pattern);
    }
    for (pattern, _) in &options.excludes {
        command.arg("--glob").arg(format!("!{pattern}"));
    }
    for name in &options.types {
        command.arg("--type").arg(to_rg_type(name));
    }

    command.arg("--").arg(&options.pattern).arg(&options.base);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).context("cannot start ripgrep"),
    };

    let stdout = child
        .stdout
        .take()
        .context("cannot capture ripgrep output")?;

    let mut rendered = String::new();
    let mut hit_limit = false;
    let mut reported = 0usize;

    if use_json {
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        let mut matches = 0usize;
        while let Some(line) = lines
            .next_line()
            .await
            .context("cannot read ripgrep output")?
        {
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let kind = value.get("type").and_then(Value::as_str);
            if !matches!(kind, Some("match") | Some("context")) {
                continue;
            }
            let Some(data) = value.get("data") else {
                continue;
            };
            let raw_path = json_str(data, "path").unwrap_or("");
            let line_number = data.get("line_number").and_then(Value::as_u64).unwrap_or(0);
            let text = json_str(data, "lines")
                .unwrap_or("")
                .trim_end_matches(['\n', '\r'])
                .to_string();
            let is_match = kind == Some("match");
            if is_match {
                matches += 1;
                if matches > options.max_results {
                    hit_limit = true;
                    break;
                }
            }
            let column = if is_match {
                submatch_column(data, &text)
            } else {
                None
            };
            let display = display_path(&options.cwd, Path::new(raw_path));
            rendered.push_str(&grep_line(&display, line_number, column, &text, is_match));
            rendered.push('\n');
        }
        reported = matches;
    } else {
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        while let Some(line) = lines
            .next_line()
            .await
            .context("cannot read ripgrep output")?
        {
            if line.trim().is_empty() {
                continue;
            }
            match options.mode {
                GrepMode::Files => {
                    rendered.push_str(&display_path(&options.cwd, Path::new(&line)));
                    rendered.push('\n');
                    reported += 1;
                }
                GrepMode::Count => {
                    if let Some((path, raw_count)) = line.rsplit_once(':') {
                        let number: usize = raw_count.trim().parse().unwrap_or(1);
                        rendered.push_str(&format!(
                            "{}: {number} match{}\n",
                            display_path(&options.cwd, Path::new(path)),
                            plural(number),
                        ));
                        reported += 1;
                    }
                }
                GrepMode::Content => unreachable!("json mode"),
            }
            if reported >= options.max_results {
                hit_limit = true;
                break;
            }
        }
    }

    if hit_limit {
        let _ = child.kill().await;
    }

    let mut stderr = String::new();
    if let Some(mut stream) = child.stderr.take() {
        let _ = stream.read_to_string(&mut stderr).await;
    }
    let status = child.wait().await.context("cannot wait for ripgrep")?;

    if !hit_limit && !status.success() && status.code() != Some(1) {
        bail!("ripgrep failed: {}", stderr.trim());
    }
    if hit_limit {
        rendered.push_str(&limit_note(options.max_results, options.mode));
    } else if reported == 0 {
        return Ok(Some(format!("No matches for '{}'", options.pattern)));
    }
    Ok(Some(rendered))
}

fn json_str<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    data.get(key)?.get("text")?.as_str()
}

fn submatch_column(data: &Value, text: &str) -> Option<usize> {
    let start = data
        .get("submatches")?
        .as_array()?
        .first()?
        .get("start")?
        .as_u64()? as usize;
    let clamped = start.min(text.len());
    Some(text[..clamped].chars().count() + 1)
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "es" }
}

fn limit_note(max_results: usize, mode: GrepMode) -> String {
    let noun = if mode == GrepMode::Content {
        "matches"
    } else {
        "results"
    };
    format!("\n... (stopped at {max_results} {noun})")
}

fn to_rg_type(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "rs" => "rust".to_string(),
        "py" | "py3" => "python".to_string(),
        "js" => "javascript".to_string(),
        "ts" | "tsx" => "typescript".to_string(),
        "sh" | "bash" | "zsh" => "sh".to_string(),
        "rb" => "ruby".to_string(),
        "objective_c" | "objc" => "objc".to_string(),
        "make" | "mk" => "make".to_string(),
        "yaml" | "yml" => "yaml".to_string(),
        "cpp" | "hpp" | "cc" => "cpp".to_string(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// fallback walker (no ripgrep installed)
// ---------------------------------------------------------------------------

fn fallback_grep(options: GrepOptions) -> Result<String> {
    let pattern = if options.fixed_strings {
        regex::escape(&options.pattern)
    } else {
        options.pattern.clone()
    };
    let regex = RegexBuilder::new(&pattern)
        .case_insensitive(!options.case_sensitive)
        .multi_line(options.multiline)
        .dot_matches_new_line(options.multiline)
        .build()
        .with_context(|| format!("invalid pattern '{}'", options.pattern))?;

    let walker = WalkBuilder::new(&options.base)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .require_git(false)
        .follow_links(false)
        .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".git")
        .build();

    let mut content_blocks: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut counts: Vec<(String, usize)> = Vec::new();
    let mut total = 0usize;

    for entry in walker {
        if total >= options.max_results {
            break;
        }
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if !entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        if let Some((_, matcher)) = &options.include {
            let relative = path.strip_prefix(&options.base).unwrap_or(path);
            if !glob_matches(matcher, relative) {
                continue;
            }
        }
        let excluded = options.excludes.iter().any(|(_, matcher)| {
            matcher.is_match(path)
                || path
                    .file_name()
                    .map(|name| matcher.is_match(Path::new(name)))
                    .unwrap_or(false)
                || path
                    .to_str()
                    .map(|text| matcher.is_match(text))
                    .unwrap_or(false)
        });
        if excluded {
            continue;
        }
        if !type_matches(&options.types, path) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.len() > MAX_FALLBACK_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if bytes.iter().take(8_000).any(|byte| *byte == 0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };

        let display = display_path(&options.cwd, path);
        match options.mode {
            GrepMode::Files => {
                if regex.is_match(text) {
                    files.push(display);
                    total += 1;
                }
            }
            GrepMode::Count => {
                let matches = if options.multiline {
                    regex.find_iter(text).count()
                } else {
                    text.lines().filter(|line| regex.is_match(line)).count()
                };
                if matches > 0 {
                    counts.push((display, matches));
                    total += 1;
                }
            }
            GrepMode::Content => {
                let block = fallback_content(&options, &regex, &display, text, &mut total);
                if !block.is_empty() {
                    content_blocks.push(block);
                }
            }
        }
        if total >= options.max_results {
            break;
        }
    }

    let mut output = match options.mode {
        GrepMode::Content => content_blocks.join("\n"),
        GrepMode::Files if files.is_empty() => {
            return Ok(format!("No matches for '{}'", options.pattern));
        }
        GrepMode::Files => files.join("\n"),
        GrepMode::Count if counts.is_empty() => {
            return Ok(format!("No matches for '{}'", options.pattern));
        }
        GrepMode::Count => counts
            .iter()
            .map(|(path, count)| format!("{path}: {count} match{}", plural(*count)))
            .collect::<Vec<_>>()
            .join("\n"),
    };

    if output.is_empty() {
        return Ok(format!("No matches for '{}'", options.pattern));
    }
    if total >= options.max_results {
        output.push_str(&limit_note(options.max_results, options.mode));
    }
    Ok(output)
}

/// Render one file's content-mode matches into a block (context supported).
fn fallback_content(
    options: &GrepOptions,
    regex: &regex::Regex,
    display: &str,
    text: &str,
    total: &mut usize,
) -> String {
    let limit = options.max_results;
    let mut out = String::new();

    if options.multiline {
        for (per_file, found) in regex.find_iter(text).enumerate() {
            if *total >= limit || options.max_per_file.is_some_and(|cap| per_file >= cap) {
                break;
            }
            let (number, column) = line_col(text, found.start());
            out.push_str(&format!(
                "{display}:{number}:{column}:{}\n",
                truncate_line(found.as_str())
            ));
            *total += 1;
        }
        return out;
    }

    let lines: Vec<&str> = text.lines().collect();
    let mut match_numbers: Vec<usize> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if regex.is_match(line) {
            match_numbers.push(index);
            if options
                .max_per_file
                .is_some_and(|cap| match_numbers.len() >= cap)
            {
                break;
            }
        }
    }
    if match_numbers.is_empty() {
        return out;
    }

    let render_match = |out: &mut String, index: usize| {
        let raw = lines[index];
        let start = regex.find(raw).map(|found| found.start()).unwrap_or(0);
        let column = raw[..start].chars().count() + 1;
        out.push_str(&format!(
            "{display}:{number}:{column}:{}\n",
            truncate_line(raw),
            number = index + 1,
        ));
    };

    // Context windows may overlap; walk runs of shown lines.
    if options.has_context() {
        let mut shown = vec![false; lines.len()];
        let mut match_flags = vec![false; lines.len()];
        for &index in &match_numbers {
            if *total >= limit {
                break;
            }
            match_flags[index] = true;
            let start = index.saturating_sub(options.context_before);
            let end = (index + options.context_after + 1).min(lines.len());
            shown[start..end].fill(true);
            *total += 1;
        }
        let mut index = 0usize;
        while index < lines.len() {
            if !shown[index] {
                index += 1;
                continue;
            }
            if match_flags[index] {
                render_match(&mut out, index);
            } else {
                out.push_str(&format!(
                    "{display}-{number}:{}\n",
                    truncate_line(lines[index]),
                    number = index + 1,
                ));
            }
            index += 1;
        }
    } else {
        for &index in &match_numbers {
            if *total >= limit {
                break;
            }
            render_match(&mut out, index);
            *total += 1;
        }
    }
    out
}

/// Map a byte offset in `text` to 1-based line and column numbers.
fn line_col(text: &str, offset: usize) -> (u64, usize) {
    let clamped = offset.min(text.len());
    let prefix = &text[..clamped];
    let line_number = prefix.matches('\n').count() + 1;
    let column = prefix
        .rsplit('\n')
        .next()
        .map(|line| line.chars().count() + 1)
        .unwrap_or(1);
    (line_number as u64, column)
}

fn type_matches(types: &[String], path: &Path) -> bool {
    if types.is_empty() {
        return true;
    }
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    types.iter().any(|name| extension == extension_of(name))
}

/// Map a type name to a file extension for the fallback walker.
fn extension_of(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "rust" => "rs".to_string(),
        "py" | "python" => "py".to_string(),
        "js" | "javascript" => "js".to_string(),
        "ts" | "tsx" | "typescript" => "ts".to_string(),
        "sh" | "bash" | "zsh" | "shell" => "sh".to_string(),
        "rb" | "ruby" => "rb".to_string(),
        "cpp" | "hpp" | "cc" => "cpp".to_string(),
        "h" => "h".to_string(),
        "go" => "go".to_string(),
        other => other.trim_start_matches("*.").to_string(),
    }
}

// ---------------------------------------------------------------------------
// glob
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct GlobHit {
    display: String,
    modified: Option<std::time::SystemTime>,
}

#[derive(Default)]
pub struct Glob;

#[async_trait]
impl Tool for Glob {
    fn name(&self) -> &'static str {
        "glob"
    }

    fn description(&self) -> &'static str {
        "Find files and directories by glob pattern (e.g. '**/*.rs', 'src/**/*.toml'). \
         Respects .gitignore and skips hidden entries by default. Supports file/dir filters, \
         exclude globs, and path or mtime sorting."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "pattern": {"type": "string", "description": "Glob pattern matched against paths relative to 'path'."},
                "path": {"type": "string", "description": "Directory to search. Defaults to the workspace root."},
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 5000,
                    "description": "Maximum entries to return. Default 200."
                },
                "hidden": {"type": "boolean", "description": "Include dotfiles. Default false."},
                "kind": {
                    "type": "string",
                    "enum": ["file", "dir", "both"],
                    "description": "Return only files, only directories, or both. Default both."
                },
                "exclude": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Glob patterns to skip."
                },
                "sort": {
                    "type": "string",
                    "enum": ["path", "mtime"],
                    "description": "Sort by path (default) or modification time (newest first)."
                }
            }),
            &["pattern"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let pattern = required_str(&args, "pattern")?.to_string();
        if pattern.trim().is_empty() {
            bail!("pattern must not be empty");
        }
        let base = match optional_str(&args, "path").filter(|input| !input.trim().is_empty()) {
            Some(input) => ctx.resolve(input)?,
            None => ctx.cwd.clone(),
        };
        if !base.is_dir() {
            bail!("{} is not a directory", ctx.display(&base));
        }
        let limit = optional_usize(&args, "limit")?
            .unwrap_or(200)
            .clamp(1, 5_000);
        let hidden = optional_bool(&args, "hidden", false)?;
        let kind = optional_str(&args, "kind").unwrap_or("both").to_string();
        if !matches!(kind.as_str(), "file" | "dir" | "both") {
            bail!("kind must be file, dir, or both (got '{kind}')");
        }
        let sort = optional_str(&args, "sort").unwrap_or("path").to_string();
        if !matches!(sort.as_str(), "path" | "mtime") {
            bail!("sort must be path or mtime (got '{sort}')");
        }
        let excludes = parse_globs(&args, "exclude")?;
        let matcher = build_matcher_glob(&pattern)?;

        let cwd = ctx.cwd.clone();
        let (text, truncated) = tokio::task::spawn_blocking(move || {
            collect_globs(
                &base, &cwd, &matcher, &excludes, limit, hidden, &kind, &sort, &pattern,
            )
        })
        .await
        .context("glob worker failed")??;

        Ok(ToolOutput::text(text).with_truncated(truncated))
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_globs(
    base: &Path,
    cwd: &Path,
    matcher: &GlobMatcher,
    excludes: &[String],
    limit: usize,
    hidden: bool,
    kind: &str,
    sort: &str,
    pattern: &str,
) -> Result<(String, bool)> {
    let exclude_matchers: Vec<(String, GlobMatcher)> = build_glob_set(excludes, "exclude")?;
    let mut hits: Vec<GlobHit> = Vec::new();
    let walker = WalkBuilder::new(base)
        .hidden(!hidden)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .require_git(false)
        .follow_links(false)
        .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".git")
        .build();

    for entry in walker.flatten() {
        if entry.depth() == 0 {
            continue;
        }
        let relative = entry.path().strip_prefix(base).unwrap_or(entry.path());
        if !glob_matches(matcher, relative) {
            continue;
        }
        if exclude_matchers.iter().any(|(_, exclude)| {
            exclude.is_match(entry.path())
                || exclude.is_match(relative)
                || entry
                    .file_name()
                    .to_str()
                    .map(|name| exclude.is_match(name))
                    .unwrap_or(false)
        }) {
            continue;
        }
        let is_dir = entry
            .file_type()
            .map(|type_kind| type_kind.is_dir())
            .unwrap_or(false);
        if (kind == "file" && is_dir) || (kind == "dir" && !is_dir) {
            continue;
        }
        let mut display = display_path(cwd, entry.path());
        if is_dir {
            display.push('/');
        }
        hits.push(GlobHit {
            display,
            modified: entry
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok()),
        });
    }

    if hits.is_empty() {
        return Ok((format!("No files matching '{pattern}'"), false));
    }

    match sort {
        "mtime" => hits.sort_by(|a, b| {
            b.modified
                .cmp(&a.modified)
                .then_with(|| a.display.cmp(&b.display))
        }),
        _ => hits.sort_by(|a, b| a.display.cmp(&b.display)),
    }

    let mut output = String::new();
    for hit in hits.iter().take(limit) {
        output.push_str(&hit.display);
        output.push('\n');
    }
    let truncated = hits.len() > limit;
    if truncated {
        output.push_str(&format!("\n... (stopped at {limit} entries)"));
    }
    Ok((output, truncated))
}

fn glob_matches(matcher: &GlobMatcher, relative: &Path) -> bool {
    if matcher.is_match(relative) {
        return true;
    }
    // Friendly behaviour: "*.rs" should also match nested files.
    if !relative.to_string_lossy().contains('/') {
        false
    } else {
        relative
            .file_name()
            .map(|name| matcher.is_match(name))
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ToolsConfig;
    use serde_json::json;
    use tempfile::tempdir;

    fn context(root: &Path) -> ToolContext {
        ToolContext::from_config(root, &ToolsConfig::default()).unwrap()
    }

    #[tokio::test]
    async fn grep_finds_matches() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/a.rs"),
            "fn main() {\n    let needle = 1;\n}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("b.txt"), "nothing here\n").unwrap();
        let ctx = context(dir.path());

        let output = Grep
            .execute(json!({"pattern": "needle"}), &ctx)
            .await
            .unwrap();
        assert!(
            output.content.contains("src/a.rs:2:"),
            "got: {}",
            output.content
        );
        assert!(output.content.contains("needle"));
        assert!(!output.content.contains("b.txt"));
    }

    #[tokio::test]
    async fn grep_respects_glob_and_fixed_strings() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "let x = a.b;\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "a.b\n").unwrap();
        let ctx = context(dir.path());

        let output = Grep
            .execute(
                json!({"pattern": "a.b", "fixed_strings": true, "glob": "**/*.rs"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            output.content.contains("a.rs:1:"),
            "got: {}",
            output.content
        );
        assert!(!output.content.contains("b.txt"));
    }

    #[tokio::test]
    async fn grep_reports_no_matches() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let ctx = context(dir.path());
        let output = Grep
            .execute(json!({"pattern": "absent"}), &ctx)
            .await
            .unwrap();
        assert!(
            output.content.starts_with("No matches"),
            "got: {}",
            output.content
        );
    }

    #[tokio::test]
    async fn grep_files_and_count_modes() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hit\nhit\nno\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "clean\n").unwrap();
        let ctx = context(dir.path());

        let files = Grep
            .execute(json!({"pattern": "hit", "mode": "files"}), &ctx)
            .await
            .unwrap();
        assert_eq!(files.content.trim(), "a.txt", "got: {}", files.content);

        let counts = Grep
            .execute(json!({"pattern": "hit", "mode": "count"}), &ctx)
            .await
            .unwrap();
        assert!(
            counts.content.contains("a.txt: 2 match"),
            "got: {}",
            counts.content
        );
        assert!(!counts.content.contains("b.txt"));
    }

    #[tokio::test]
    async fn grep_context_lines() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "l1\nl2\nhit\nl4\nl5\n").unwrap();
        let ctx = context(dir.path());
        let output = Grep
            .execute(
                json!({"pattern": "hit", "context_before": 1, "context_after": 1}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            output.content.contains("a.txt-2:"),
            "got: {}",
            output.content
        );
        assert!(output.content.contains("l2"), "got: {}", output.content);
        assert!(
            output.content.contains("a.txt:3:"),
            "got: {}",
            output.content
        );
        assert!(output.content.contains("hit"), "got: {}", output.content);
        assert!(
            output.content.contains("a.txt-4:"),
            "got: {}",
            output.content
        );
        assert!(output.content.contains("l4"), "got: {}", output.content);
    }

    #[tokio::test]
    async fn grep_context_as_single_value() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "top\nmiddle\nhit\nbottom\n").unwrap();
        let ctx = context(dir.path());
        let output = Grep
            .execute(json!({"pattern": "hit", "context": 1}), &ctx)
            .await
            .unwrap();
        assert!(output.content.contains("middle"), "got: {}", output.content);
        assert!(output.content.contains("hit"), "got: {}", output.content);
        assert!(output.content.contains("bottom"), "got: {}", output.content);
    }

    #[tokio::test]
    async fn grep_type_and_exclude_filters() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "needle\n").unwrap();
        std::fs::write(dir.path().join("b.py"), "needle\n").unwrap();
        std::fs::write(dir.path().join("c.rs"), "needle\n").unwrap();
        let ctx = context(dir.path());

        let typed = Grep
            .execute(json!({"pattern": "needle", "type": "rs"}), &ctx)
            .await
            .unwrap();
        assert!(typed.content.contains("a.rs"), "got: {}", typed.content);
        assert!(typed.content.contains("c.rs"));
        assert!(!typed.content.contains("b.py"), "got: {}", typed.content);

        let excluded = Grep
            .execute(json!({"pattern": "needle", "exclude": ["c.rs"]}), &ctx)
            .await
            .unwrap();
        assert!(
            !excluded.content.contains("c.rs"),
            "got: {}",
            excluded.content
        );
        assert!(excluded.content.contains("a.rs"));
    }

    #[tokio::test]
    async fn grep_multiline_matches_across_lines() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "start\nend\n").unwrap();
        let ctx = context(dir.path());
        let output = Grep
            .execute(json!({"pattern": "start\nend", "multiline": true}), &ctx)
            .await
            .unwrap();
        assert!(
            output.content.contains("start") && output.content.contains("end"),
            "got: {}",
            output.content
        );
    }

    #[tokio::test]
    async fn grep_max_per_file_caps_matches() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x\nx\nx\nx\n").unwrap();
        let ctx = context(dir.path());
        let output = Grep
            .execute(
                json!({"pattern": "x", "max_per_file": 2, "max_results": 10}),
                &ctx,
            )
            .await
            .unwrap();
        let count = output
            .content
            .lines()
            .filter(|line| line.contains("a.txt:") && !line.ends_with(':'))
            .count();
        assert!(count <= 2, "got: {}", output.content);
    }

    #[tokio::test]
    async fn glob_finds_nested_files() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/nested")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/nested/b.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/c.txt"), "").unwrap();
        let ctx = context(dir.path());

        let output = Glob
            .execute(json!({"pattern": "**/*.rs"}), &ctx)
            .await
            .unwrap();
        assert!(
            output.content.contains("src/a.rs"),
            "got: {}",
            output.content
        );
        assert!(output.content.contains("src/nested/b.rs"));
        assert!(!output.content.contains("c.txt"));
    }

    #[tokio::test]
    async fn glob_without_slash_matches_basenames() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "").unwrap();
        let ctx = context(dir.path());

        let output = Glob
            .execute(json!({"pattern": "*.rs"}), &ctx)
            .await
            .unwrap();
        assert!(
            output.content.contains("src/a.rs"),
            "got: {}",
            output.content
        );
    }

    #[tokio::test]
    async fn glob_kind_and_exclude() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/skip.rs"), "").unwrap();
        let ctx = context(dir.path());

        let dirs = Glob
            .execute(json!({"pattern": "**/*", "kind": "dir"}), &ctx)
            .await
            .unwrap();
        assert!(!dirs.content.contains("a.rs"), "got: {}", dirs.content);
        assert!(
            dirs.content.trim().ends_with("src/"),
            "got: {}",
            dirs.content
        );

        let excluded = Glob
            .execute(json!({"pattern": "**/*.rs", "exclude": ["skip.rs"]}), &ctx)
            .await
            .unwrap();
        assert!(
            !excluded.content.contains("skip.rs"),
            "got: {}",
            excluded.content
        );
        assert!(excluded.content.contains("src/a.rs"));
    }

    #[tokio::test]
    async fn glob_respects_gitignore() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("build")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "build/\n").unwrap();
        std::fs::write(dir.path().join("build/out.rs"), "").unwrap();
        std::fs::write(dir.path().join("src.rs"), "").unwrap();
        let ctx = context(dir.path());

        let output = Glob
            .execute(json!({"pattern": "**/*.rs"}), &ctx)
            .await
            .unwrap();
        assert!(
            !output.content.contains("build/out.rs"),
            "got: {}",
            output.content
        );
        assert!(output.content.contains("src.rs"));
    }
}
