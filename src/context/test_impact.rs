//! Map changed files to likely test files using the repo-map cache.

use std::path::Path;

/// Test-like files that import or sit beside the changed files.
pub fn impacted_tests(cwd: &Path, changed: &[String]) -> Vec<String> {
    let Some(map) = crate::context::repo_map::load(cwd) else {
        return Vec::new();
    };
    let changed: Vec<String> = changed
        .iter()
        .map(|path| path.trim_start_matches("./").replace('\\', "/"))
        .collect();
    let stems: Vec<String> = changed
        .iter()
        .filter_map(|path| Path::new(path).file_stem().and_then(|stem| stem.to_str()))
        .map(|stem| stem.to_ascii_lowercase())
        .collect();
    let mut symbol_file: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for file in &map.files {
        for symbol in &file.symbols {
            symbol_file.insert(symbol.name.as_str(), file.path.as_str());
        }
    }
    let mut impacted = Vec::new();
    for file in &map.files {
        if !is_test_file(&file.path) {
            continue;
        }
        let path_lower = file.path.to_ascii_lowercase();
        let same_dir = changed
            .iter()
            .any(|changed_path| Path::new(changed_path).parent() == Path::new(&file.path).parent());
        let imports_changed = file.imports.iter().any(|import| {
            let import = import.to_ascii_lowercase();
            stems
                .iter()
                .any(|stem| !stem.is_empty() && import.contains(stem))
        });
        let named_for_changed = stems
            .iter()
            .any(|stem| !stem.is_empty() && path_lower.contains(stem));
        let calls_changed = file.calls.iter().any(|call| {
            symbol_file
                .get(call.as_str())
                .is_some_and(|path| changed.iter().any(|changed_path| changed_path == path))
        });
        if same_dir || imports_changed || named_for_changed || calls_changed {
            impacted.push(file.path.clone());
        }
    }
    impacted.sort();
    impacted.dedup();
    impacted
}

fn is_test_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    lower.starts_with("tests/")
        || lower.contains("/tests/")
        || lower.contains("/test/")
        || name.starts_with("test_")
        || name.ends_with("_test.rs")
        || name.ends_with("_test.py")
        || name.ends_with(".test.js")
        || name.ends_with(".test.ts")
        || name.ends_with("_test.go")
        || name.contains(".spec.")
}

/// Narrow a generic test command to impacted files when it is safe.
pub fn narrow_verify_command(cwd: &Path, command: &str, changed: &[String]) -> Option<String> {
    let impacted = impacted_tests(cwd, changed);
    if impacted.is_empty() {
        return None;
    }
    let command = command.trim();
    if command == "cargo test" || command == "cargo test --quiet" {
        let integration = impacted
            .iter()
            .find_map(|path| path.strip_prefix("tests/"))
            .and_then(|path| path.strip_suffix(".rs"))
            .map(str::to_string);
        if let Some(name) = integration {
            return Some(format!("cargo test --test {name}"));
        }
        let first = impacted.first()?;
        let stem = Path::new(first).file_stem()?.to_str()?;
        return Some(format!("cargo test {stem}"));
    }
    if command.starts_with("pytest") {
        return Some(format!(
            "pytest -q {}",
            impacted
                .iter()
                .map(|path| shell_quote(path))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    None
}

fn shell_quote(value: &str) -> String {
    if value
        .chars()
        .all(|ch| ch.is_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-' | ':'))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use palicode_context::{CACHE_VERSION, FileEntry, RepoMap, SymbolKind};
    use tempfile::tempdir;

    fn write_map(root: &Path, files: Vec<(&str, Vec<&str>, Vec<&str>)>) {
        let cache = crate::context::repo_map::cache_path(root);
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        let map = RepoMap {
            version: CACHE_VERSION,
            root: root.display().to_string(),
            head: None,
            generated_at: 0,
            files: files
                .into_iter()
                .map(|(path, imports, symbols)| FileEntry {
                    path: path.to_string(),
                    language: "rust".to_string(),
                    mtime: 0,
                    size: 1,
                    centrality: 0,
                    symbols: symbols
                        .into_iter()
                        .map(|name| palicode_context::Symbol {
                            name: name.to_string(),
                            kind: SymbolKind::Function,
                            start_line: 1,
                            end_line: 2,
                            signature: None,
                        })
                        .collect(),
                    imports: imports.into_iter().map(str::to_string).collect(),
                    calls: Vec::new(),
                })
                .collect(),
        };
        std::fs::write(&cache, serde_json::to_vec(&map).unwrap()).unwrap();
    }

    #[test]
    fn finds_importing_and_adjacent_tests() {
        let dir = tempdir().unwrap();
        write_map(
            dir.path(),
            vec![
                ("src/agent.rs", vec![], vec!["Agent"]),
                ("tests/agent_test.rs", vec!["use crate::agent;"], vec![]),
                ("src/unrelated.rs", vec![], vec!["Other"]),
            ],
        );
        let impacted = impacted_tests(dir.path(), &["src/agent.rs".to_string()]);
        assert_eq!(impacted, vec!["tests/agent_test.rs"]);
        let command =
            narrow_verify_command(dir.path(), "cargo test", &["src/agent.rs".to_string()]);
        assert_eq!(command.as_deref(), Some("cargo test --test agent_test"));
    }

    #[test]
    fn leaves_unknown_commands_alone() {
        let dir = tempdir().unwrap();
        write_map(dir.path(), vec![("tests/agent_test.py", vec![], vec![])]);
        assert_eq!(
            narrow_verify_command(dir.path(), "npm test", &["src/agent.py".to_string()]),
            None
        );
    }
}
