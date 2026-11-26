//! `repo_map` tool: read the indexer's symbol cache.

use super::{Tool, ToolContext, ToolOutput, schema_object};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};

pub struct RepoMapTool;

#[async_trait]
impl Tool for RepoMapTool {
    fn name(&self) -> &'static str {
        "repo_map"
    }

    fn description(&self) -> &'static str {
        "Show a compact, token-budgeted map of repository files and symbols. Use it to orient \
         before reading files. Optionally pass a query to filter by file or symbol name."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "query": {
                    "type": "string",
                    "description": "Case-insensitive file or symbol substring. Omit for the whole map."
                },
                "max_tokens": {
                    "type": "integer",
                    "minimum": 200,
                    "maximum": 6000,
                    "description": "Approximate token budget. Default 2000."
                }
            }),
            &[],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        let budget = args
            .get("max_tokens")
            .and_then(Value::as_u64)
            .map(|value| value as usize)
            .unwrap_or(2_000)
            .clamp(200, 6_000);
        let Some(map) = crate::context::repo_map::load(&ctx.cwd) else {
            return Ok(ToolOutput::text(
                "Repo map cache not found. Run `palicode index build` (the sibling \
                 `palicode-index` binary) once, then retry. Meanwhile use grep/glob/read_file.",
            ));
        };
        let rendered = if query.is_empty() {
            palicode_context::render(&map, budget)
        } else {
            palicode_context::render_matches(&map, query, budget)
        };
        Ok(ToolOutput::text(rendered))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ToolsConfig;
    use tempfile::tempdir;

    #[tokio::test]
    async fn reports_a_missing_cache() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        let output = RepoMapTool.execute(json!({}), &ctx).await.unwrap();
        assert!(output.content.contains("Repo map cache not found"));
    }

    #[tokio::test]
    async fn renders_a_cached_map() {
        let dir = tempdir().unwrap();
        let path = crate::context::repo_map::cache_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let map = palicode_context::RepoMap {
            version: palicode_context::CACHE_VERSION,
            root: dir.path().display().to_string(),
            head: None,
            generated_at: 0,
            files: vec![palicode_context::FileEntry {
                path: "src/lib.rs".to_string(),
                language: "rust".to_string(),
                mtime: 0,
                size: 1,
                centrality: 2,
                symbols: vec![palicode_context::Symbol {
                    name: "run".to_string(),
                    kind: palicode_context::SymbolKind::Function,
                    start_line: 1,
                    end_line: 2,
                    signature: None,
                }],
                imports: Vec::new(),
                calls: Vec::new(),
            }],
        };
        std::fs::write(&path, serde_json::to_vec(&map).unwrap()).unwrap();
        let ctx = ToolContext::from_config(dir.path(), &ToolsConfig::default()).unwrap();
        let output = RepoMapTool
            .execute(json!({"query": "run"}), &ctx)
            .await
            .unwrap();
        assert!(output.content.contains("src/lib.rs"));
        assert!(output.content.contains("fn run"));
    }
}
