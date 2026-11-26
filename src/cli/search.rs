//! `palicode search` across sessions, symbols, and code.

use anyhow::{Context, Result};
use clap::ValueEnum;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SearchKind {
    Session,
    Symbol,
    Code,
    All,
}

pub fn run(cwd: &Path, query: &str, kind: SearchKind, limit: usize, json: bool) -> Result<()> {
    let limit = limit.clamp(1, 500);
    let sessions = matches!(kind, SearchKind::Session | SearchKind::All)
        .then(|| session_hits(cwd, query, limit))
        .transpose()?
        .unwrap_or_default();
    let symbols = matches!(kind, SearchKind::Symbol | SearchKind::All)
        .then(|| symbol_hits(cwd, query, limit))
        .unwrap_or_default();
    let code = matches!(kind, SearchKind::Code | SearchKind::All)
        .then(|| crate::context::semantic::keyword_search(cwd, query, limit))
        .unwrap_or_default();

    if json {
        let sessions: Vec<serde_json::Value> = sessions
            .iter()
            .map(|hit| {
                serde_json::json!({
                    "kind": "session",
                    "session_id": hit.session_id,
                    "title": hit.title,
                    "role": hit.role,
                    "seq": hit.seq,
                    "content": hit.content,
                })
            })
            .collect();
        let symbols: Vec<serde_json::Value> = symbols
            .iter()
            .map(|(path, name, symbol_kind, line)| {
                serde_json::json!({
                    "kind": "symbol",
                    "path": path,
                    "symbol": name,
                    "symbol_kind": symbol_kind,
                    "line": line,
                })
            })
            .collect();
        let code: Vec<serde_json::Value> = code
            .iter()
            .map(|hit| {
                serde_json::json!({
                    "kind": "code",
                    "path": hit.path,
                    "line": hit.start_line,
                    "score": hit.score,
                    "snippet": hit.snippet,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "sessions": sessions,
                "symbols": symbols,
                "code": code,
            }))?
        );
        return Ok(());
    }

    let mut any = false;
    if !sessions.is_empty() {
        any = true;
        for hit in &sessions {
            println!(
                "session  {}  {:<9}  {}  ·  {}",
                hit.session_id,
                hit.role,
                hit.title,
                crate::util::text::one_line(&hit.content, 160)
            );
        }
    }
    if !symbols.is_empty() {
        any = true;
        for (path, name, symbol_kind, line) in &symbols {
            println!("symbol   {path}:{line}  {symbol_kind} {name}");
        }
    }
    if !code.is_empty() {
        any = true;
        for hit in &code {
            println!(
                "code     {}:{}  {}",
                hit.path,
                hit.start_line,
                crate::util::text::one_line(&hit.snippet, 160)
            );
        }
    }
    if !any {
        println!("No matches for '{query}'.");
    }
    Ok(())
}

fn session_hits(
    cwd: &Path,
    query: &str,
    limit: usize,
) -> Result<Vec<crate::state::MessageSearchHit>> {
    let store = crate::state::StateStore::open().context("cannot open state database")?;
    store.search_messages(&cwd.display().to_string(), query, limit)
}

fn symbol_hits(cwd: &Path, query: &str, limit: usize) -> Vec<(String, String, String, u32)> {
    let Some(map) = crate::context::repo_map::load(cwd) else {
        return Vec::new();
    };
    let query = query.to_ascii_lowercase();
    let mut hits = Vec::new();
    for file in &map.files {
        for symbol in &file.symbols {
            if hits.len() >= limit {
                return hits;
            }
            if symbol.name.to_ascii_lowercase().contains(&query)
                || file.path.to_ascii_lowercase().contains(&query)
            {
                hits.push((
                    file.path.clone(),
                    symbol.name.clone(),
                    symbol.kind.label().to_string(),
                    symbol.start_line,
                ));
            }
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn finds_symbols_in_the_repo_map() {
        let dir = tempdir().unwrap();
        let cache = crate::context::repo_map::cache_path(dir.path());
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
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
                centrality: 0,
                symbols: vec![palicode_context::Symbol {
                    name: "authenticate".to_string(),
                    kind: palicode_context::SymbolKind::Function,
                    start_line: 4,
                    end_line: 9,
                    signature: None,
                }],
                imports: Vec::new(),
                calls: Vec::new(),
            }],
        };
        std::fs::write(&cache, serde_json::to_vec(&map).unwrap()).unwrap();
        let hits = symbol_hits(dir.path(), "auth", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "src/lib.rs");
        assert_eq!(hits[0].1, "authenticate");
        assert_eq!(hits[0].3, 4);
    }
}
