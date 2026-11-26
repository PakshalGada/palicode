//! palicode-index: repo map builder and query tool.
//!
//! Writes `.palicode/cache/repo-map.json` for the main binary to read. The
//! indexer is a separate binary so tree-sitter grammars never enter the TUI.

mod extract;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use ignore::WalkBuilder;
use palicode_context::{CACHE_VERSION, FileEntry, RepoMap, Symbol};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_FILES: usize = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    Rust,
    TypeScript,
    Tsx,
    JavaScript,
    Python,
    Go,
}

impl Language {
    fn from_path(path: &Path) -> Option<Self> {
        match path
            .extension()
            .and_then(|extension| extension.to_str())?
            .to_ascii_lowercase()
            .as_str()
        {
            "rs" => Some(Language::Rust),
            "ts" | "mts" | "cts" => Some(Language::TypeScript),
            "tsx" => Some(Language::Tsx),
            "js" | "mjs" | "cjs" | "jsx" => Some(Language::JavaScript),
            "py" | "pyi" => Some(Language::Python),
            "go" => Some(Language::Go),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Language::Rust => "rust",
            Language::TypeScript => "typescript",
            Language::Tsx => "tsx",
            Language::JavaScript => "javascript",
            Language::Python => "python",
            Language::Go => "go",
        }
    }

    fn is_typescript(self) -> bool {
        matches!(self, Language::TypeScript | Language::Tsx)
    }

    fn ts_language(self) -> tree_sitter::Language {
        match self {
            Language::Rust => tree_sitter_rust::LANGUAGE.into(),
            Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Language::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Language::Python => tree_sitter_python::LANGUAGE.into(),
            Language::Go => tree_sitter_go::LANGUAGE.into(),
        }
    }
}

#[derive(Parser)]
#[command(
    name = "palicode-index",
    version,
    about = "Build and query palicode's repo map"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Build (or incrementally refresh) the repo map cache
    Build {
        /// Repository root (default: current directory)
        #[arg(long, value_name = "DIR")]
        root: Option<PathBuf>,
        /// Cache path (default: <root>/.palicode/cache/repo-map.json)
        #[arg(long, value_name = "FILE")]
        cache: Option<PathBuf>,
        /// Print a JSON summary
        #[arg(long)]
        json: bool,
    },
    /// Rebuild in a polling loop (Ctrl-C to stop)
    Watch {
        #[arg(long, value_name = "DIR")]
        root: Option<PathBuf>,
        #[arg(long, value_name = "FILE")]
        cache: Option<PathBuf>,
        /// Seconds between checks
        #[arg(long, default_value_t = 2)]
        interval_secs: u64,
    },
    /// Show files that call a symbol, and the defining file's callees
    Graph {
        symbol: String,
        #[arg(long, value_name = "DIR")]
        root: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Deterministic source codemods
    Codemod {
        #[command(subcommand)]
        action: CodemodAction,
    },
    /// Query files and symbols from the cache
    Query {
        #[arg(value_name = "QUERY", trailing_var_arg = true)]
        query: Vec<String>,
        #[arg(long, value_name = "DIR")]
        root: Option<PathBuf>,
        #[arg(long, value_name = "FILE")]
        cache: Option<PathBuf>,
        /// Token budget for text output
        #[arg(long, default_value_t = 2_000)]
        budget: usize,
        /// Print matches as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum CodemodAction {
    /// Rename every identifier matching OLD to NEW
    RenameSymbol {
        old: String,
        new: String,
        #[arg(long, value_name = "DIR")]
        root: Option<PathBuf>,
        /// Print a JSON summary
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Serialize)]
struct CodemodSummary {
    files: usize,
    replacements: usize,
}

#[derive(Debug, Serialize)]
struct BuildSummary {
    root: String,
    cache: String,
    files: usize,
    symbols: usize,
    parsed: usize,
    reused: usize,
    elapsed_ms: u128,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Build { root, cache, json } => {
            let root = root.unwrap_or(std::env::current_dir()?);
            let cache = cache.unwrap_or_else(|| default_cache_path(&root));
            let started = std::time::Instant::now();
            let (map, stats) = build_map(&root)?;
            write_map(&cache, &map)?;
            let summary = BuildSummary {
                root: root.display().to_string(),
                cache: cache.display().to_string(),
                files: map.files.len(),
                symbols: map.symbol_count(),
                parsed: stats.parsed,
                reused: stats.reused,
                elapsed_ms: started.elapsed().as_millis(),
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!(
                    "indexed {} files ({} symbols) in {} ms; {} parsed, {} reused",
                    summary.files,
                    summary.symbols,
                    summary.elapsed_ms,
                    summary.parsed,
                    summary.reused
                );
                println!("cache: {}", summary.cache);
            }
        }
        Command::Watch {
            root,
            cache,
            interval_secs,
        } => {
            let root = root.unwrap_or(std::env::current_dir()?);
            let cache = cache.unwrap_or_else(|| default_cache_path(&root));
            loop {
                match build_map(&root).and_then(|(map, _)| {
                    write_map(&cache, &map)?;
                    Ok(map)
                }) {
                    Ok(map) => eprintln!(
                        "indexed {} files / {} symbols -> {}",
                        map.files.len(),
                        map.symbol_count(),
                        cache.display()
                    ),
                    Err(error) => eprintln!("index failed: {error:#}"),
                }
                std::thread::sleep(std::time::Duration::from_secs(interval_secs.max(1)));
            }
        }
        Command::Graph { symbol, root, json } => {
            let root = root.unwrap_or(std::env::current_dir()?);
            let cache = default_cache_path(&root);
            let map = read_map(&cache)?;
            let callers: Vec<&str> = map
                .files
                .iter()
                .filter(|file| file.calls.iter().any(|call| call == &symbol))
                .map(|file| file.path.as_str())
                .collect();
            let defining = map.files.iter().find(|file| {
                file.symbols
                    .iter()
                    .any(|candidate| candidate.name == symbol)
            });
            let callees: Vec<&str> = defining
                .map(|file| file.calls.iter().map(String::as_str).collect())
                .unwrap_or_default();
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "symbol": symbol,
                        "callers": callers,
                        "defined_in": defining.map(|file| file.path.as_str()),
                        "callees": callees,
                    })
                );
            } else {
                println!("symbol: {symbol}");
                println!(
                    "defined in: {}",
                    defining
                        .map(|file| file.path.as_str())
                        .unwrap_or("(not found)")
                );
                println!(
                    "callers: {}",
                    if callers.is_empty() {
                        "(none)".to_string()
                    } else {
                        callers.join(", ")
                    }
                );
                println!(
                    "file callees: {}",
                    if callees.is_empty() {
                        "(none)".to_string()
                    } else {
                        callees.join(", ")
                    }
                );
            }
        }
        Command::Codemod { action } => match action {
            CodemodAction::RenameSymbol {
                old,
                new,
                root,
                json,
            } => {
                let root = root.unwrap_or(std::env::current_dir()?);
                let summary = codemod_rename(&root, &old, &new)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&summary)?);
                } else {
                    println!(
                        "renamed '{}' to '{}' in {} files ({} replacements)",
                        old, new, summary.files, summary.replacements
                    );
                }
            }
        },
        Command::Query {
            query,
            root,
            cache,
            budget,
            json,
        } => {
            let root = root.unwrap_or(std::env::current_dir()?);
            let cache = cache.unwrap_or_else(|| default_cache_path(&root));
            let map = read_map(&cache)?;
            let query = query.join(" ");
            if json {
                let files: Vec<&FileEntry> = map.matches(&query);
                println!("{}", serde_json::to_string_pretty(&files)?);
            } else {
                println!("{}", palicode_context::render_matches(&map, &query, budget));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Default)]
struct BuildStats {
    parsed: usize,
    reused: usize,
}

fn default_cache_path(root: &Path) -> PathBuf {
    root.join(".palicode").join("cache").join("repo-map.json")
}

fn build_map(root: &Path) -> Result<(RepoMap, BuildStats)> {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let existing = read_map(&default_cache_path(&root))
        .ok()
        .filter(|map| map.version == CACHE_VERSION);
    let mut cached: HashMap<String, FileEntry> = existing
        .map(|map| {
            map.files
                .into_iter()
                .map(|file| (file.path.clone(), file))
                .collect()
        })
        .unwrap_or_default();
    let mut files = Vec::new();
    let mut stats = BuildStats::default();
    let walker = WalkBuilder::new(&root)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .build();
    for entry in walker.flatten() {
        if files.len() >= MAX_FILES {
            break;
        }
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if path.components().any(|component| {
            matches!(
                component,
                std::path::Component::Normal(name)
                    if name == ".git" || name == "target" || name == "node_modules" || name == "dist"
            )
        }) {
            continue;
        }
        let Some(language) = Language::from_path(path) else {
            continue;
        };
        let Ok(relative) = path.strip_prefix(&root) else {
            continue;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        let Ok(metadata) = path.metadata() else {
            continue;
        };
        let mtime = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let size = metadata.len();
        if let Some(previous) = cached.remove(&relative)
            && previous.mtime == mtime
            && previous.size == size
            && previous.language == language.name()
        {
            files.push(previous);
            stats.reused += 1;
            continue;
        }
        let Ok(source) = std::fs::read_to_string(path) else {
            continue;
        };
        let Ok(extracted) = extract::extract(language, &source) else {
            continue;
        };
        stats.parsed += 1;
        files.push(FileEntry {
            path: relative,
            language: language.name().to_string(),
            mtime,
            size,
            centrality: 0,
            symbols: extracted
                .symbols
                .into_iter()
                .map(|symbol| Symbol {
                    name: symbol.name,
                    kind: symbol.kind,
                    start_line: symbol.start_line,
                    end_line: symbol.end_line,
                    signature: symbol.signature,
                })
                .collect(),
            imports: extracted.imports,
            calls: extracted.calls,
        });
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    compute_centrality(&mut files);
    let map = RepoMap {
        version: CACHE_VERSION,
        root: root.display().to_string(),
        head: head_stamp(&root),
        generated_at: now_epoch(),
        files,
    };
    Ok((map, stats))
}

fn compute_centrality(files: &mut [FileEntry]) {
    let mut by_module: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, file) in files.iter().enumerate() {
        for key in module_keys(&file.path) {
            by_module.entry(key).or_default().push(index);
        }
    }
    let mut counts = vec![0u32; files.len()];
    for (index, file) in files.iter().enumerate() {
        for import in &file.imports {
            let mut seen = HashSet::new();
            for segment in import_segments(import) {
                if !seen.insert(segment.clone()) {
                    continue;
                }
                if let Some(targets) = by_module.get(&segment) {
                    for target in targets {
                        if *target != index {
                            counts[*target] = counts[*target].saturating_add(1);
                        }
                    }
                }
            }
        }
    }
    for (index, count) in counts.into_iter().enumerate() {
        files[index].centrality = count;
    }
}

fn module_keys(path: &str) -> Vec<String> {
    let path = Path::new(path);
    let mut keys = Vec::new();
    if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
        if matches!(stem, "mod" | "index" | "lib" | "main" | "__init__") {
            if let Some(parent) = path.parent().and_then(|parent| parent.file_name()) {
                keys.push(parent.to_string_lossy().to_ascii_lowercase());
            }
        } else {
            keys.push(stem.to_ascii_lowercase());
        }
    }
    keys
}

fn import_segments(import: &str) -> Vec<String> {
    import
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_' && ch != ':' && ch != '/' && ch != '.')
        .flat_map(|part| part.split([':', '/', '.']))
        .map(|part| part.trim().to_ascii_lowercase())
        .filter(|part| part.len() > 1)
        .collect()
}

fn codemod_rename(root: &Path, old: &str, new: &str) -> Result<CodemodSummary> {
    if old.trim().is_empty() || new.trim().is_empty() {
        anyhow::bail!("old and new names must not be empty");
    }
    let mut files = 0usize;
    let mut replacements = 0usize;
    let walker = WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .build();
    for entry in walker.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if path.components().any(|component| {
            matches!(
                component,
                std::path::Component::Normal(name)
                    if name == ".git" || name == "target" || name == "node_modules" || name == "dist"
            )
        }) {
            continue;
        }
        let Some(language) = Language::from_path(path) else {
            continue;
        };
        let Ok(source) = std::fs::read_to_string(path) else {
            continue;
        };
        let mut parser = tree_sitter::Parser::new();
        if parser.set_language(&language.ts_language()).is_err() {
            continue;
        }
        let Some(tree) = parser.parse(&source, None) else {
            continue;
        };
        let mut ranges = Vec::new();
        collect_identifiers(tree.root_node(), &source, old, &mut ranges);
        if ranges.is_empty() {
            continue;
        }
        let mut updated = source.clone().into_bytes();
        ranges.sort_by_key(|(start, _)| *start);
        for (start, end) in ranges.iter().rev() {
            updated.splice(*start..*end, new.bytes());
        }
        let Ok(text) = String::from_utf8(updated) else {
            continue;
        };
        std::fs::write(path, text)?;
        files += 1;
        replacements += ranges.len();
    }
    Ok(CodemodSummary {
        files,
        replacements,
    })
}

fn collect_identifiers(
    node: tree_sitter::Node<'_>,
    source: &str,
    old: &str,
    ranges: &mut Vec<(usize, usize)>,
) {
    if matches!(
        node.kind(),
        "identifier"
            | "type_identifier"
            | "field_identifier"
            | "property_identifier"
            | "shorthand_property_identifier"
            | "package_identifier"
    ) && node
        .utf8_text(source.as_bytes())
        .map(|text| text == old)
        .unwrap_or(false)
    {
        ranges.push((node.start_byte(), node.end_byte()));
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_identifiers(child, source, old, ranges);
    }
}

fn read_map(path: &Path) -> Result<RepoMap> {
    let bytes =
        std::fs::read(path).with_context(|| format!("cannot read repo map {}", path.display()))?;
    let map: RepoMap = serde_json::from_slice(&bytes).context("invalid repo map JSON")?;
    Ok(map)
}

fn write_map(path: &Path, map: &RepoMap) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let bytes = serde_json::to_vec(map)?;
    let temporary = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn head_stamp(root: &Path) -> Option<String> {
    let git = root.join(".git");
    let git_dir = if git.is_file() {
        let contents = std::fs::read_to_string(&git).ok()?;
        let target = contents.strip_prefix("gitdir:")?.trim();
        let path = Path::new(target);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        }
    } else {
        git
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(reference) = head.strip_prefix("ref:") {
        let reference = reference.trim();
        let value = std::fs::read_to_string(git_dir.join(reference))
            .ok()
            .map(|value| value.trim().to_string())
            .unwrap_or_default();
        Some(format!("{reference}@{value}"))
    } else {
        Some(head.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_rust_symbols_and_imports() {
        let source = r#"
use std::collections::{HashMap, HashSet};

pub fn alpha() { beta(); }
fn beta() {}
struct Beta;
impl Beta {
    fn method(&self) {}
}
"#;
        let extracted = extract::extract(Language::Rust, source).unwrap();
        let names: Vec<&str> = extracted
            .symbols
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect();
        assert!(names.contains(&"alpha"));
        assert!(names.contains(&"Beta"));
        assert!(names.contains(&"method"));
        assert!(
            extracted
                .imports
                .iter()
                .any(|line| line.contains("HashMap"))
        );
    }

    #[test]
    fn extracts_typescript_python_and_go_symbols() {
        let ts = "export function greet() {}\nclass Service { run() {} }";
        let extracted = extract::extract(Language::TypeScript, ts).unwrap();
        assert!(
            extracted
                .symbols
                .iter()
                .any(|symbol| symbol.name == "greet")
        );
        assert!(
            extracted
                .symbols
                .iter()
                .any(|symbol| symbol.name == "Service")
        );

        let python = "def main():\n    pass\nclass App:\n    pass\n";
        let extracted = extract::extract(Language::Python, python).unwrap();
        assert!(extracted.symbols.iter().any(|symbol| symbol.name == "main"));
        assert!(extracted.symbols.iter().any(|symbol| symbol.name == "App"));

        let go = "package main\nfunc Run() {}\ntype Server struct{}\n";
        let extracted = extract::extract(Language::Go, go).unwrap();
        assert!(extracted.symbols.iter().any(|symbol| symbol.name == "Run"));
        assert!(
            extracted
                .symbols
                .iter()
                .any(|symbol| symbol.name == "Server")
        );
    }

    #[test]
    fn renames_identifiers_without_touching_strings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            "fn old_name() { old_name(); println!(\"old_name\"); }\n",
        )
        .unwrap();
        let summary = codemod_rename(dir.path(), "old_name", "new_name").unwrap();
        assert_eq!(summary.files, 1);
        assert_eq!(summary.replacements, 2);
        let text = std::fs::read_to_string(dir.path().join("lib.rs")).unwrap();
        assert!(text.contains("fn new_name()"));
        assert!(text.contains("new_name();"));
        assert!(text.contains("println!(\"old_name\")"));
    }

    #[test]
    fn computes_centrality_from_imports() {
        let mut files = vec![
            FileEntry {
                path: "src/agent.rs".to_string(),
                language: "rust".to_string(),
                mtime: 0,
                size: 0,
                centrality: 0,
                symbols: Vec::new(),
                imports: Vec::new(),
                calls: Vec::new(),
            },
            FileEntry {
                path: "src/main.rs".to_string(),
                language: "rust".to_string(),
                mtime: 0,
                size: 0,
                centrality: 0,
                symbols: Vec::new(),
                imports: vec!["use crate::agent::Agent;".to_string()],
                calls: Vec::new(),
            },
        ];
        compute_centrality(&mut files);
        assert_eq!(files[0].centrality, 1);
    }
}
