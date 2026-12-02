//! Feature-gated Rhai Code Mode.
//!
//! The `execute` tool runs a small read-only Rhai script with bounded host
//! functions. It is only built with `--features code-mode`; the default binary
//! pays no runtime or dependency cost.

use super::{Tool, ToolContext, ToolOutput, required_str, schema_object};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use regex::Regex;
use rhai::{Dynamic, Engine, EvalAltResult, Position};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_SCRIPT_BYTES: usize = 64 * 1024;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_OPERATIONS: u64 = 200_000;
const MAX_WALL_TIME: Duration = Duration::from_secs(5);

pub struct ExecuteTool;

#[async_trait]
impl Tool for ExecuteTool {
    fn name(&self) -> &'static str {
        "execute"
    }

    fn description(&self) -> &'static str {
        "Run a short read-only Rhai script. Host functions: read_file(path), \
         list_dir(path), grep(pattern, path), git_status(), git_diff(). \
         No filesystem writes, shell, network, or model calls. Bounded to \
         200k operations, 5s, and 64 KB of output."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "code": {
                    "type": "string",
                    "description": "Rhai source. Return a value or use print()."
                }
            }),
            &["code"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let code = required_str(&args, "code")?.trim().to_string();
        if code.is_empty() {
            bail!("code must not be empty");
        }
        if code.len() > MAX_SCRIPT_BYTES {
            bail!("code is too large (limit {MAX_SCRIPT_BYTES} bytes)");
        }
        let ctx = ctx.clone();
        let task = tokio::task::spawn_blocking(move || run_script(&ctx, &code));
        let result = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .context("code mode timed out")?
            .context("code mode task failed")??;
        Ok(ToolOutput::text(result))
    }
}

fn run_script(ctx: &ToolContext, code: &str) -> Result<String> {
    let started = Instant::now();
    let printed = Arc::new(Mutex::new(String::new()));
    let print_sink = Arc::clone(&printed);
    let mut engine = Engine::new();
    engine.set_max_operations(MAX_OPERATIONS);
    engine.set_max_call_levels(32);
    engine.set_max_string_size(MAX_OUTPUT_BYTES);
    engine.set_max_array_size(10_000);
    engine.set_max_map_size(10_000);
    engine.set_max_expr_depths(64, 64);
    engine.on_print(move |text| {
        if let Ok(mut sink) = print_sink.lock()
            && sink.len() < MAX_OUTPUT_BYTES
        {
            sink.push_str(text);
            sink.push('\n');
        }
    });
    engine.on_progress(move |_| {
        if started.elapsed() > MAX_WALL_TIME {
            Some(Dynamic::from("code mode time limit reached"))
        } else {
            None
        }
    });

    let host = ctx.clone();
    engine.register_fn(
        "read_file",
        move |path: &str| -> std::result::Result<String, Box<EvalAltResult>> {
            host_read_file(&host, path).map_err(rhai_error)
        },
    );
    let host = ctx.clone();
    engine.register_fn(
        "list_dir",
        move |path: &str| -> std::result::Result<String, Box<EvalAltResult>> {
            host_list_dir(&host, path).map_err(rhai_error)
        },
    );
    let host = ctx.clone();
    engine.register_fn(
        "grep",
        move |pattern: &str, path: &str| -> std::result::Result<String, Box<EvalAltResult>> {
            host_grep(&host, pattern, path).map_err(rhai_error)
        },
    );
    let host = ctx.clone();
    engine.register_fn(
        "git_status",
        move || -> std::result::Result<String, Box<EvalAltResult>> {
            host_command(&host, &["status", "--short"])
                .map(|text| truncate(&text, MAX_OUTPUT_BYTES))
                .map_err(rhai_error)
        },
    );
    let host = ctx.clone();
    engine.register_fn(
        "git_diff",
        move || -> std::result::Result<String, Box<EvalAltResult>> {
            host_command(&host, &["diff", "--stat"])
                .map(|text| truncate(&text, MAX_OUTPUT_BYTES))
                .map_err(rhai_error)
        },
    );

    let value = engine
        .eval::<Dynamic>(code)
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    let mut output = printed.lock().map(|text| text.clone()).unwrap_or_default();
    if !value.is_unit() {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&format!("{value:?}"));
    }
    Ok(truncate(&output, MAX_OUTPUT_BYTES))
}

fn rhai_error(error: anyhow::Error) -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorRuntime(
        error.to_string().into(),
        Position::NONE,
    ))
}

fn host_read_file(ctx: &ToolContext, raw: &str) -> Result<String> {
    let path = ctx.resolve(raw)?;
    if !path.is_file() {
        bail!("{} is not a file", path.display());
    }
    let bytes = std::fs::read(&path)?;
    if bytes.len() > MAX_OUTPUT_BYTES {
        bail!("file is larger than the code-mode limit");
    }
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

fn host_list_dir(ctx: &ToolContext, raw: &str) -> Result<String> {
    let path = ctx.resolve(raw)?;
    let mut entries: Vec<String> = std::fs::read_dir(&path)?
        .flatten()
        .map(|entry| {
            let suffix = if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                "/"
            } else {
                ""
            };
            format!("{}{suffix}", entry.file_name().to_string_lossy())
        })
        .collect();
    entries.sort();
    Ok(entries.join("\n"))
}

fn host_grep(ctx: &ToolContext, pattern: &str, raw: &str) -> Result<String> {
    let regex = Regex::new(pattern).context("invalid grep pattern")?;
    let root = ctx.resolve(raw)?;
    let mut matches = Vec::new();
    if root.is_file() {
        scan_file(&root, &regex, &mut matches)?;
    } else {
        for entry in walkdir::WalkDir::new(&root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                !entry.file_name().to_string_lossy().starts_with('.')
                    && entry.file_name() != "target"
                    && entry.file_name() != "node_modules"
            })
            .flatten()
        {
            if entry.file_type().is_file() && entry.path().extension().is_some() {
                scan_file(entry.path(), &regex, &mut matches)?;
            }
            if matches.len() >= 200 {
                break;
            }
        }
    }
    Ok(matches.join("\n"))
}

fn scan_file(path: &Path, regex: &Regex, matches: &mut Vec<String>) -> Result<()> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(());
    };
    for (index, line) in text.lines().enumerate() {
        if regex.is_match(line) {
            matches.push(format!("{}:{}: {}", path.display(), index + 1, line.trim()));
            if matches.len() >= 200 {
                break;
            }
        }
    }
    Ok(())
}

fn host_command(ctx: &ToolContext, args: &[&str]) -> Result<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(&ctx.cwd)
        .args(args)
        .output()
        .context("cannot run git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn truncate(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… [truncated]", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ToolsConfig;
    use tempfile::tempdir;

    fn ctx(root: &Path) -> ToolContext {
        ToolContext::from_config(root, &ToolsConfig::default()).unwrap()
    }

    #[test]
    fn reads_files_and_lists_directories() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "code mode").unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        let ctx = ctx(dir.path());
        assert_eq!(host_read_file(&ctx, "note.txt").unwrap(), "code mode");
        assert!(host_list_dir(&ctx, ".").unwrap().contains("note.txt"));
        assert!(host_list_dir(&ctx, ".").unwrap().contains("src/"));
    }

    #[test]
    fn rejects_paths_outside_the_workspace() {
        let dir = tempdir().unwrap();
        let ctx = ctx(dir.path());
        assert!(host_read_file(&ctx, "../secret.txt").is_err());
    }

    #[test]
    fn enforces_the_output_limit() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("big.txt"), "x".repeat(MAX_OUTPUT_BYTES + 1)).unwrap();
        let ctx = ctx(dir.path());
        let error = host_read_file(&ctx, "big.txt").unwrap_err();
        assert!(error.to_string().contains("larger"));
    }

    #[test]
    fn enforces_the_operation_limit() {
        let dir = tempdir().unwrap();
        let ctx = ctx(dir.path());
        let error = run_script(&ctx, "let x = 0; while true { x += 1; }").unwrap_err();
        assert!(
            error.to_string().contains("operations") || error.to_string().contains("limit"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn execute_tool_runs_a_script() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hello").unwrap();
        let ctx = ctx(dir.path());
        let output = ExecuteTool
            .execute(json!({"code": "read_file(\"note.txt\")"}), &ctx)
            .await
            .unwrap();
        assert!(output.content.contains("hello"));
    }
}
