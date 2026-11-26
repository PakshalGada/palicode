//! Symbol-aware text edits based on the indexer's repo-map ranges.
//!
//! The main binary never parses source code; it reads symbol line ranges from
//! `.palicode/cache/repo-map.json` and edits exactly that span.

use super::{Tool, ToolContext, ToolOutput, schema_object};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use similar::TextDiff;

pub struct ReplaceSymbol;
pub struct InsertAfterSymbol;

#[async_trait]
impl Tool for ReplaceSymbol {
    fn name(&self) -> &'static str {
        "replace_symbol"
    }

    fn description(&self) -> &'static str {
        "Replace a whole function/class/struct by name using the repo-map symbol range. \
         Prefer this over guessing old_string windows."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "path": {"type": "string", "description": "File path relative to the workspace."},
                "symbol": {"type": "string", "description": "Exact symbol name from the repo map."},
                "new_text": {"type": "string", "description": "Replacement text for the symbol's full line range."}
            }),
            &["path", "symbol", "new_text"],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        edit_symbol(&args, ctx, SymbolEdit::Replace)
    }
}

#[async_trait]
impl Tool for InsertAfterSymbol {
    fn name(&self) -> &'static str {
        "insert_after_symbol"
    }

    fn description(&self) -> &'static str {
        "Insert text immediately after a named function/class/struct using the repo-map range."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "path": {"type": "string", "description": "File path relative to the workspace."},
                "symbol": {"type": "string", "description": "Exact symbol name from the repo map."},
                "text": {"type": "string", "description": "Text to insert after the symbol's last line."}
            }),
            &["path", "symbol", "text"],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        edit_symbol(&args, ctx, SymbolEdit::InsertAfter)
    }
}

enum SymbolEdit {
    Replace,
    InsertAfter,
}

fn edit_symbol(args: &Value, ctx: &ToolContext, edit: SymbolEdit) -> Result<ToolOutput> {
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .context("path is required")?
        .trim()
        .trim_start_matches("./")
        .replace('\\', "/");
    let symbol = args
        .get("symbol")
        .and_then(Value::as_str)
        .context("symbol is required")?
        .trim();
    let text = match edit {
        SymbolEdit::Replace => args.get("new_text").and_then(Value::as_str),
        SymbolEdit::InsertAfter => args.get("text").and_then(Value::as_str),
    }
    .context("text is required")?;
    let map = crate::context::repo_map::load(&ctx.cwd).context(
        "repo map cache not found; run `palicode index build` before using symbol edits",
    )?;
    let file = map
        .files
        .iter()
        .find(|file| file.path == path)
        .with_context(|| format!("'{path}' is not in the repo map; run `palicode index build`"))?;
    let symbol_entry = file
        .symbols
        .iter()
        .find(|candidate| candidate.name == symbol)
        .with_context(|| {
            format!(
                "symbol '{symbol}' not found in {path}; names: {}",
                file.symbols
                    .iter()
                    .take(12)
                    .map(|symbol| symbol.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
    let absolute = ctx.resolve(&path)?;
    let previous = std::fs::read_to_string(&absolute)
        .with_context(|| format!("cannot read {}", absolute.display()))?;
    crate::tools::file_history::note_mutation(&ctx.history, &absolute, Some(previous.as_bytes()));

    let mut lines: Vec<String> = previous.lines().map(str::to_string).collect();
    let start = (symbol_entry.start_line as usize).saturating_sub(1);
    let end = (symbol_entry.end_line as usize).min(lines.len());
    if start >= end {
        bail!(
            "repo map range for '{symbol}' is stale ({}..{}); rebuild the index",
            symbol_entry.start_line,
            symbol_entry.end_line
        );
    }
    let current_span = lines[start..end].join("\n");
    if !current_span.contains(symbol) {
        bail!(
            "repo map range for '{symbol}' no longer matches the file; run `palicode index build` and retry"
        );
    }
    match edit {
        SymbolEdit::Replace => {
            let mut replacement: Vec<String> = text.lines().map(str::to_string).collect();
            if replacement.is_empty() {
                replacement.push(String::new());
            }
            lines.splice(start..end, replacement);
        }
        SymbolEdit::InsertAfter => {
            let inserted: Vec<String> = text.lines().map(str::to_string).collect();
            lines.splice(end..end, inserted);
        }
    }
    let mut updated = lines.join("\n");
    if previous.ends_with('\n') {
        updated.push('\n');
    }
    if updated == previous {
        return Ok(ToolOutput::text(format!(
            "{path}: no change ({symbol} already matches)"
        )));
    }
    crate::util::fsio::write_atomic(&absolute, updated.as_bytes())
        .with_context(|| format!("cannot write {}", absolute.display()))?;
    let diff = TextDiff::from_lines(&previous, &updated)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{path}"), &format!("b/{path}"))
        .to_string();
    Ok(ToolOutput::text(format!(
        "{} {} in {path} (lines {}..{})",
        match edit {
            SymbolEdit::Replace => "Replaced",
            SymbolEdit::InsertAfter => "Inserted after",
        },
        symbol,
        symbol_entry.start_line,
        symbol_entry.end_line
    ))
    .with_diff(diff))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ToolsConfig;
    use palicode_context::{CACHE_VERSION, FileEntry, RepoMap, Symbol, SymbolKind};
    use tempfile::tempdir;

    fn write_map(root: &std::path::Path, path: &str, symbol: &str, start: u32, end: u32) {
        let cache = crate::context::repo_map::cache_path(root);
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        let map = RepoMap {
            version: CACHE_VERSION,
            root: root.display().to_string(),
            head: None,
            generated_at: 0,
            files: vec![FileEntry {
                path: path.to_string(),
                language: "rust".to_string(),
                mtime: 0,
                size: 1,
                centrality: 0,
                symbols: vec![Symbol {
                    name: symbol.to_string(),
                    kind: SymbolKind::Function,
                    start_line: start,
                    end_line: end,
                    signature: None,
                }],
                imports: Vec::new(),
                calls: Vec::new(),
            }],
        };
        std::fs::write(&cache, serde_json::to_vec(&map).unwrap()).unwrap();
    }

    #[tokio::test]
    async fn replaces_a_symbol_range() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            "fn other() {}\nfn run() {\n    old();\n}\n",
        )
        .unwrap();
        write_map(dir.path(), "lib.rs", "run", 2, 4);
        let ctx = ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        let output = ReplaceSymbol
            .execute(
                json!({"path": "lib.rs", "symbol": "run", "new_text": "fn run() {\n    new();\n}"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(output.content.contains("Replaced run"));
        let text = std::fs::read_to_string(dir.path().join("lib.rs")).unwrap();
        assert!(text.contains("fn run() {\n    new();\n}"));
        assert!(!text.contains("old()"));
    }

    #[tokio::test]
    async fn inserts_after_a_symbol() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "fn run() {\n}\n").unwrap();
        write_map(dir.path(), "lib.rs", "run", 1, 2);
        let ctx = ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        InsertAfterSymbol
            .execute(
                json!({"path": "lib.rs", "symbol": "run", "text": "fn added() {}"}),
                &ctx,
            )
            .await
            .unwrap();
        let text = std::fs::read_to_string(dir.path().join("lib.rs")).unwrap();
        assert!(text.contains("fn run() {\n}\nfn added() {}"));
    }
}
