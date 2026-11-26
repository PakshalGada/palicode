//! Shared repo-map types and rendering.
//!
//! The indexer (`palicode-index`) writes this structure to
//! `.palicode/cache/repo-map.json`; the main binary only reads and renders it.

use serde::{Deserialize, Serialize};

pub const CACHE_VERSION: u32 = 2;
pub const DEFAULT_TOKEN_BUDGET: usize = 2_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RepoMap {
    pub version: u32,
    pub root: String,
    pub head: Option<String>,
    pub generated_at: u64,
    pub files: Vec<FileEntry>,
}

impl RepoMap {
    pub fn is_current(&self) -> bool {
        self.version == CACHE_VERSION
    }

    pub fn symbol_count(&self) -> usize {
        self.files.iter().map(|file| file.symbols.len()).sum()
    }

    /// Files and symbols matching a case-insensitive query.
    pub fn matches(&self, query: &str) -> Vec<&FileEntry> {
        let query = query.trim().to_ascii_lowercase();
        if query.is_empty() {
            return self.files.iter().collect();
        }
        self.files
            .iter()
            .filter(|file| {
                file.path.to_ascii_lowercase().contains(&query)
                    || file
                        .symbols
                        .iter()
                        .any(|symbol| symbol.name.to_ascii_lowercase().contains(&query))
            })
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FileEntry {
    pub path: String,
    pub language: String,
    pub mtime: u64,
    pub size: u64,
    /// How many other files import this one. Higher is more central.
    #[serde(default)]
    pub centrality: u32,
    #[serde(default)]
    pub symbols: Vec<Symbol>,
    #[serde(default)]
    pub imports: Vec<String>,
    /// Function/callee names invoked in this file (file-level call graph).
    #[serde(default)]
    pub calls: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Symbol {
    pub name: String,
    pub kind: SymbolKind,
    pub start_line: u32,
    pub end_line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SymbolKind {
    Function,
    Method,
    Class,
    Struct,
    Enum,
    Trait,
    Interface,
    Module,
    Constant,
    Type,
    Variable,
    Macro,
    Other,
}

impl SymbolKind {
    pub fn label(self) -> &'static str {
        match self {
            SymbolKind::Function => "fn",
            SymbolKind::Method => "method",
            SymbolKind::Class => "class",
            SymbolKind::Struct => "struct",
            SymbolKind::Enum => "enum",
            SymbolKind::Trait => "trait",
            SymbolKind::Interface => "interface",
            SymbolKind::Module => "mod",
            SymbolKind::Constant => "const",
            SymbolKind::Type => "type",
            SymbolKind::Variable => "var",
            SymbolKind::Macro => "macro",
            SymbolKind::Other => "item",
        }
    }
}

/// Approximate tokens; the indexer and main binary must agree without sharing
/// the main crate.
pub fn estimate_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4).max(1)
}

/// Render a token-budgeted overview. Central files come first.
pub fn render(map: &RepoMap, token_budget: usize) -> String {
    if map.files.is_empty() {
        return "(repo map is empty)".to_string();
    }
    let budget = token_budget.max(200);
    let mut files: Vec<&FileEntry> = map.files.iter().collect();
    files.sort_by(|left, right| {
        right
            .centrality
            .cmp(&left.centrality)
            .then_with(|| left.path.cmp(&right.path))
    });

    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "repo map: {} files, {} symbols (centrality-ranked; use grep/read_file for details)",
        map.files.len(),
        map.symbol_count()
    ));
    for file in files {
        let header = if file.centrality > 0 {
            format!("{} [{} imports]", file.path, file.centrality)
        } else {
            file.path.clone()
        };
        if estimate_tokens(&lines.join("\n")) + estimate_tokens(&header) > budget {
            break;
        }
        lines.push(header);
        let mut symbols: Vec<&Symbol> = file.symbols.iter().collect();
        symbols.sort_by_key(|symbol| (symbol.start_line, symbol.name.clone()));
        for symbol in symbols {
            let signature = symbol
                .signature
                .as_deref()
                .map(|signature| format!(" — {signature}"))
                .unwrap_or_default();
            let line = format!("  {} {}{signature}", symbol.kind.label(), symbol.name);
            if estimate_tokens(&lines.join("\n")) + estimate_tokens(&line) > budget {
                return finish(lines, budget);
            }
            lines.push(line);
        }
    }
    finish(lines, budget)
}

fn finish(lines: Vec<String>, _budget: usize) -> String {
    lines.join("\n")
}

/// Render only matching files/symbols.
pub fn render_matches(map: &RepoMap, query: &str, token_budget: usize) -> String {
    let query_lower = query.trim().to_ascii_lowercase();
    if query_lower.is_empty() {
        return render(map, token_budget);
    }
    let mut lines = vec![format!("repo map matches for `{query}`:")];
    for file in map.matches(query) {
        lines.push(file.path.clone());
        for symbol in &file.symbols {
            if symbol.name.to_ascii_lowercase().contains(&query_lower) {
                lines.push(format!("  {} {}", symbol.kind.label(), symbol.name));
            }
        }
    }
    if lines.len() == 1 {
        lines.push("(no matching files or symbols)".to_string());
    }
    let budget = token_budget.max(200);
    let mut total = 0usize;
    let mut kept = Vec::new();
    for line in lines {
        let tokens = estimate_tokens(&line);
        if total + tokens > budget {
            break;
        }
        total += tokens;
        kept.push(line);
    }
    kept.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map() -> RepoMap {
        RepoMap {
            version: CACHE_VERSION,
            root: "/repo".to_string(),
            head: None,
            generated_at: 0,
            files: vec![
                FileEntry {
                    path: "src/main.rs".to_string(),
                    language: "rust".to_string(),
                    mtime: 0,
                    size: 10,
                    centrality: 3,
                    symbols: vec![Symbol {
                        name: "main".to_string(),
                        kind: SymbolKind::Function,
                        start_line: 1,
                        end_line: 5,
                        signature: Some("fn main()".to_string()),
                    }],
                    imports: Vec::new(),
                    calls: Vec::new(),
                },
                FileEntry {
                    path: "src/lib.rs".to_string(),
                    language: "rust".to_string(),
                    mtime: 0,
                    size: 12,
                    centrality: 8,
                    symbols: vec![Symbol {
                        name: "run".to_string(),
                        kind: SymbolKind::Function,
                        start_line: 2,
                        end_line: 9,
                        signature: None,
                    }],
                    imports: vec!["crate::main".to_string()],
                    calls: Vec::new(),
                },
            ],
        }
    }

    #[test]
    fn renders_central_files_first() {
        let rendered = render(&map(), 2_000);
        assert!(rendered.contains("src/lib.rs [8 imports]"));
        assert!(rendered.find("src/lib.rs").unwrap() < rendered.find("src/main.rs").unwrap());
        assert!(rendered.contains("fn run"));
    }

    #[test]
    fn respects_the_token_budget() {
        let mut map = map();
        for index in 0..500 {
            map.files.push(FileEntry {
                path: format!("src/module_{index}.rs"),
                language: "rust".to_string(),
                mtime: 0,
                size: 1,
                centrality: 0,
                symbols: vec![Symbol {
                    name: format!("function_{index}"),
                    kind: SymbolKind::Function,
                    start_line: 1,
                    end_line: 2,
                    signature: None,
                }],
                imports: Vec::new(),
                calls: Vec::new(),
            });
        }
        let rendered = render(&map, 200);
        assert!(estimate_tokens(&rendered) <= 210);
    }

    #[test]
    fn matches_files_and_symbols() {
        let map = map();
        assert_eq!(map.matches("run").len(), 1);
        let rendered = render_matches(&map, "run", 2_000);
        assert!(rendered.contains("src/lib.rs"));
        assert!(rendered.contains("fn run"));
    }
}
