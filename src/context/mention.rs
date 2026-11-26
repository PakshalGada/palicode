//! The `@` mention file index.
//!
//! Walking a large repository on startup would wreck first paint, so the index
//! is cached in `.palicode/cache/mentions.json` and keyed by the repository
//! head plus the working directory mtime. The TUI reads the cache
//! synchronously (a small JSON read) and a worker rebuilds it in the
//! background when it is missing or stale.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const MAX_FILES: usize = 5_000;
const MAX_DEPTH: usize = 8;

#[derive(Debug, Serialize, Deserialize)]
struct MentionCacheFile {
    version: u32,
    head: Option<String>,
    root_mtime: u64,
    #[serde(default)]
    built_at: u64,
    files: Vec<String>,
}

/// How long a cache is considered fresh enough to skip a rebuild.
const MAX_AGE_SECS: u64 = 60 * 60;

/// Path of the cache file for a project.
pub fn cache_path(cwd: &Path) -> PathBuf {
    cwd.join(".palicode").join("cache").join("mentions.json")
}

fn load_full(cwd: &Path) -> Option<MentionCacheFile> {
    let bytes = std::fs::read(cache_path(cwd)).ok()?;
    let cache: MentionCacheFile = serde_json::from_slice(&bytes).ok()?;
    if cache.version != 1 {
        return None;
    }
    if cache.head != head_stamp(cwd) || cache.root_mtime != root_mtime(cwd) {
        return None;
    }
    Some(cache)
}

/// Load the cached index when it still matches the repository state.
pub fn load_cached(cwd: &Path) -> Option<Vec<String>> {
    load_full(cwd).map(|cache| cache.files)
}

/// Return the cached index or build and persist a fresh one.
///
/// A structurally valid cache is reused even when it is old, so `@` works
/// immediately; the background rebuild only runs when the cache is stale.
pub fn load_or_build(cwd: &Path) -> Vec<String> {
    if let Some(cache) = load_full(cwd) {
        let age = now_epoch().saturating_sub(cache.built_at);
        if cache.built_at > 0 && age <= MAX_AGE_SECS {
            return cache.files;
        }
        // Old but structurally valid: rebuild now, then serve the fresh index.
        let files = build(cwd);
        let _ = save(cwd, &files);
        return files;
    }
    let files = build(cwd);
    let _ = save(cwd, &files);
    files
}

/// Build the index by walking the repository.
pub fn build(cwd: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let walker = ignore::WalkBuilder::new(cwd)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .max_depth(Some(MAX_DEPTH))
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
                    if name == ".git" || name == "target" || name == "node_modules"
            )
        }) {
            continue;
        }
        if let Ok(relative) = path.strip_prefix(cwd) {
            files.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
    files.sort();
    files
}

fn save(cwd: &Path, files: &[String]) -> std::io::Result<()> {
    let path = cache_path(cwd);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let cache = MentionCacheFile {
        version: 1,
        head: head_stamp(cwd),
        root_mtime: root_mtime(cwd),
        built_at: now_epoch(),
        files: files.to_vec(),
    };
    let bytes = serde_json::to_vec(&cache)?;
    // Atomic replace so a crash never leaves a half-written cache.
    let temporary = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, &path)?;
    Ok(())
}

/// A cheap, process-free fingerprint of the checked-out commit.
fn head_stamp(cwd: &Path) -> Option<String> {
    let git = cwd.join(".git");
    let git_dir = if git.is_file() {
        let contents = std::fs::read_to_string(&git).ok()?;
        let target = contents.strip_prefix("gitdir:")?.trim();
        let path = Path::new(target);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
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

fn root_mtime(cwd: &Path) -> u64 {
    std::fs::metadata(cwd)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn builds_and_round_trips_the_cache() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("main.rs"), "fn main() {}").unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "").unwrap();
        std::fs::create_dir_all(dir.path().join("target")).unwrap();
        std::fs::write(dir.path().join("target/junk"), "").unwrap();

        let files = load_or_build(dir.path());
        assert!(files.contains(&"main.rs".to_string()));
        assert!(files.contains(&"src/lib.rs".to_string()));
        assert!(!files.iter().any(|file| file.starts_with("target/")));

        let cached = load_cached(dir.path()).expect("cache should be readable");
        assert_eq!(cached, files);
    }

    #[test]
    fn stale_cache_is_ignored() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "").unwrap();
        let files = load_or_build(dir.path());
        assert!(!files.is_empty());
        let path = cache_path(dir.path());
        let mut cache: MentionCacheFile =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        cache.root_mtime = cache.root_mtime.wrapping_add(1);
        std::fs::write(&path, serde_json::to_vec(&cache).unwrap()).unwrap();
        assert!(load_cached(dir.path()).is_none());
    }
}
