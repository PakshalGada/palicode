//! `palicode architecture` / `explain` — structural views of the repo map.

use anyhow::{Context, Result};
use palicode_context::{FileEntry, RepoMap};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;

#[derive(Debug, Serialize)]
pub struct MermaidGraph {
    pub nodes: Vec<String>,
    pub edges: Vec<(String, String)>,
}

pub fn run_architecture(cwd: &Path, json: bool) -> Result<i32> {
    let map = crate::context::repo_map::load(cwd)
        .context("repo map cache not found; run `palicode index build`")?;
    let graph = build_graph(&map);
    if json {
        println!("{}", serde_json::to_string_pretty(&graph)?);
    } else {
        println!("{}", render_mermaid(&graph));
    }
    Ok(0)
}

pub fn run_explain(cwd: &Path, path: Option<&str>, diff: bool, json: bool) -> Result<i32> {
    let map = crate::context::repo_map::load(cwd)
        .context("repo map cache not found; run `palicode index build`")?;
    if diff {
        let files = changed_files(cwd)?;
        if json {
            let entries: Vec<&FileEntry> = map
                .files
                .iter()
                .filter(|file| files.contains(&file.path))
                .collect();
            println!("{}", serde_json::to_string_pretty(&entries)?);
        } else if entries(&map, &files).is_empty() {
            println!("No changed files found in the repo map.");
        } else {
            for file in entries(&map, &files) {
                print_file(file);
            }
        }
        return Ok(0);
    }
    if let Some(path) = path {
        let path = path.trim_start_matches("./");
        let Some(file) = map.files.iter().find(|file| file.path == path) else {
            anyhow::bail!("'{path}' is not in the repo map; run `palicode index build`");
        };
        if json {
            println!("{}", serde_json::to_string_pretty(file)?);
        } else {
            print_file(file);
        }
        return Ok(0);
    }
    let mut files: Vec<&FileEntry> = map.files.iter().collect();
    files.sort_by(|left, right| {
        right
            .centrality
            .cmp(&left.centrality)
            .then_with(|| left.path.cmp(&right.path))
    });
    if json {
        println!("{}", serde_json::to_string_pretty(&map)?);
    } else {
        println!("{} files · {} symbols", map.files.len(), map.symbol_count());
        println!("\nmost central files:");
        for file in files.iter().take(15) {
            println!(
                "  {:<48} {:>3} imports  {} symbols",
                file.path,
                file.centrality,
                file.symbols.len()
            );
        }
        println!("\n{}", render_mermaid(&build_graph(&map)));
    }
    Ok(0)
}

fn entries<'a>(map: &'a RepoMap, files: &BTreeSet<String>) -> Vec<&'a FileEntry> {
    map.files
        .iter()
        .filter(|file| files.contains(&file.path))
        .collect()
}

fn print_file(file: &FileEntry) {
    println!(
        "{} ({} · {} symbols)",
        file.path,
        file.language,
        file.symbols.len()
    );
    for symbol in &file.symbols {
        println!(
            "  {:<8} {:<32} line {}-{}",
            symbol.kind.label(),
            symbol.name,
            symbol.start_line,
            symbol.end_line
        );
    }
    if !file.imports.is_empty() {
        println!("  imports:");
        for import in file.imports.iter().take(12) {
            println!("    {import}");
        }
    }
    if !file.calls.is_empty() {
        println!(
            "  calls: {}",
            file.calls
                .iter()
                .take(16)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    println!();
}

fn changed_files(cwd: &Path) -> Result<BTreeSet<String>> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["diff", "--name-only", "HEAD"])
        .output()
        .context("cannot run git diff")?;
    let mut files = BTreeSet::new();
    if output.status.success() {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let line = line.trim();
            if !line.is_empty() {
                files.insert(line.replace('\\', "/"));
            }
        }
    }
    Ok(files)
}

pub fn build_graph(map: &RepoMap) -> MermaidGraph {
    let mut modules: HashMap<String, String> = HashMap::new();
    for file in &map.files {
        for key in module_keys(&file.path) {
            modules.entry(key).or_insert_with(|| file.path.clone());
        }
    }
    let mut nodes: Vec<String> = Vec::new();
    let mut node_ids: HashMap<String, String> = HashMap::new();
    let mut edges = BTreeSet::new();
    let mut files: Vec<&FileEntry> = map.files.iter().collect();
    files.sort_by(|left, right| {
        right
            .centrality
            .cmp(&left.centrality)
            .then_with(|| left.path.cmp(&right.path))
    });
    for file in files.into_iter().take(80) {
        let id = format!("n{}", nodes.len());
        node_ids.insert(file.path.clone(), id);
        nodes.push(file.path.clone());
    }
    for file in &map.files {
        let Some(source) = node_ids.get(&file.path) else {
            continue;
        };
        for import in &file.imports {
            for segment in import_segments(import) {
                if let Some(target_path) = modules.get(&segment)
                    && target_path != &file.path
                    && let Some(target) = node_ids.get(target_path)
                {
                    edges.insert((source.clone(), target.clone()));
                }
            }
        }
    }
    MermaidGraph {
        nodes,
        edges: edges.into_iter().collect(),
    }
}

pub fn render_mermaid(graph: &MermaidGraph) -> String {
    let mut lines = vec!["```mermaid".to_string(), "graph LR".to_string()];
    for (index, path) in graph.nodes.iter().enumerate() {
        let id = format!("n{index}");
        let label = path.replace('"', "");
        lines.push(format!("  {id}[\"{label}\"]"));
    }
    for (source, target) in &graph.edges {
        lines.push(format!("  {source} --> {target}"));
    }
    lines.push("```".to_string());
    lines.join("\n")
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

#[cfg(test)]
mod tests {
    use super::*;
    use palicode_context::{CACHE_VERSION, FileEntry, RepoMap};
    use tempfile::tempdir;

    fn file(path: &str, imports: Vec<&str>, centrality: u32) -> FileEntry {
        FileEntry {
            path: path.to_string(),
            language: "rust".to_string(),
            mtime: 0,
            size: 1,
            centrality,
            symbols: Vec::new(),
            imports: imports.into_iter().map(str::to_string).collect(),
            calls: Vec::new(),
        }
    }

    #[test]
    fn builds_and_renders_edges() {
        let map = RepoMap {
            version: CACHE_VERSION,
            root: "/repo".to_string(),
            head: None,
            generated_at: 0,
            files: vec![
                file("src/main.rs", vec!["use crate::agent::Agent;"], 1),
                file("src/agent.rs", Vec::new(), 4),
            ],
        };
        let graph = build_graph(&map);
        assert_eq!(graph.nodes.len(), 2);
        assert_eq!(graph.edges.len(), 1);
        let rendered = render_mermaid(&graph);
        assert!(rendered.contains("graph LR"));
        assert!(rendered.contains("-->"));
    }

    #[test]
    fn parses_import_segments() {
        let segments = import_segments("use crate::agent::mod_file;");
        assert!(segments.contains(&"agent".to_string()));
    }

    #[test]
    fn explain_finds_file_and_diff() {
        let dir = tempdir().unwrap();
        let cache = crate::context::repo_map::cache_path(dir.path());
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        let map = RepoMap {
            version: CACHE_VERSION,
            root: dir.path().display().to_string(),
            head: None,
            generated_at: 0,
            files: vec![file("src/lib.rs", Vec::new(), 1)],
        };
        std::fs::write(&cache, serde_json::to_vec(&map).unwrap()).unwrap();
        assert_eq!(
            run_explain(dir.path(), Some("src/lib.rs"), false, false).unwrap(),
            0
        );
    }
}
