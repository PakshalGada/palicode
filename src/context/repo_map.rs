//! Repo map cache access for the main binary.
//!
//! The tree-sitter indexer is a separate `palicode-index` binary. This module
//! only reads its JSON cache and renders a token-budgeted prompt section.

use palicode_context::{DEFAULT_TOKEN_BUDGET, RepoMap};
use std::path::{Path, PathBuf};

pub fn cache_path(cwd: &Path) -> PathBuf {
    cwd.join(".palicode").join("cache").join("repo-map.json")
}

pub fn load(cwd: &Path) -> Option<RepoMap> {
    let bytes = std::fs::read(cache_path(cwd)).ok()?;
    let map: RepoMap = serde_json::from_slice(&bytes).ok()?;
    map.is_current().then_some(map)
}

pub fn is_available(cwd: &Path) -> bool {
    load(cwd).is_some()
}

/// Rendered map wrapped for the system prompt.
pub fn prompt_section(cwd: &Path, token_budget: usize) -> Option<String> {
    let map = load(cwd)?;
    let rendered = palicode_context::render(&map, token_budget);
    Some(format!("<repo_map>\n{rendered}\n</repo_map>"))
}

/// Missing-cache hint. Kept short: it is part of the prompt, not the UI.
pub fn hint() -> &'static str {
    "(No repo map cache yet. Run `palicode index build` once for a compact symbol overview of this repository.)"
}

/// The default budget used when injecting into the prompt.
pub fn default_budget() -> usize {
    DEFAULT_TOKEN_BUDGET
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn missing_cache_is_absent() {
        let dir = tempdir().unwrap();
        assert!(load(dir.path()).is_none());
        assert!(prompt_section(dir.path(), 200).is_none());
    }

    #[test]
    fn renders_a_cached_map() {
        let dir = tempdir().unwrap();
        let path = cache_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let map = palicode_context::RepoMap {
            version: palicode_context::CACHE_VERSION,
            root: dir.path().display().to_string(),
            head: None,
            generated_at: 0,
            files: vec![palicode_context::FileEntry {
                path: "src/main.rs".to_string(),
                language: "rust".to_string(),
                mtime: 0,
                size: 1,
                centrality: 1,
                symbols: vec![palicode_context::Symbol {
                    name: "main".to_string(),
                    kind: palicode_context::SymbolKind::Function,
                    start_line: 1,
                    end_line: 3,
                    signature: Some("fn main()".to_string()),
                }],
                imports: Vec::new(),
                calls: Vec::new(),
            }],
        };
        std::fs::write(&path, serde_json::to_vec(&map).unwrap()).unwrap();
        let section = prompt_section(dir.path(), 500).unwrap();
        assert!(section.contains("<repo_map>"));
        assert!(section.contains("fn main"));
    }
}
