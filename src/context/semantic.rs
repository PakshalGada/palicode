//! Opt-in local semantic index and hybrid retrieval.
//!
//! Chunks come from repo-map symbol ranges (or fixed windows), are embedded by
//! a local Ollama endpoint, and stored in `.palicode/cache/semantic.db`. No
//! remote embedding endpoint is used unless `[semantic] allow_remote = true`.

use crate::config::{RetrievalConfig, SemanticConfig};
use anyhow::{Context, Result, bail};
use ignore::WalkBuilder;
use rusqlite::{Connection, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static INDEXING: AtomicBool = AtomicBool::new(false);

struct IndexGuard;

impl Drop for IndexGuard {
    fn drop(&mut self) {
        INDEXING.store(false, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexStats {
    pub files: usize,
    pub chunks: usize,
    pub embedded: usize,
    pub reused: usize,
    pub skipped_files: usize,
    pub elapsed_ms: u128,
    pub model: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub path: String,
    pub chunks: usize,
    pub files: usize,
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Hit {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub score: f32,
    pub snippet: String,
}

impl Hit {
    pub fn location(&self) -> String {
        format!("{}:{}", self.path, self.start_line)
    }
}

pub fn db_path(cwd: &Path) -> PathBuf {
    cwd.join(".palicode").join("cache").join("semantic.db")
}

pub fn is_indexing() -> bool {
    INDEXING.load(Ordering::Relaxed)
}

/// Build or incrementally refresh the semantic index.
pub async fn index(cwd: &Path, cfg: &SemanticConfig) -> Result<IndexStats> {
    if INDEXING.swap(true, Ordering::Relaxed) {
        bail!("semantic index is already running");
    }
    let _guard = IndexGuard;
    let started = Instant::now();
    let mut stats = index_inner(cwd, cfg).await?;
    stats.elapsed_ms = started.elapsed().as_millis();
    Ok(stats)
}

async fn index_inner(cwd: &Path, cfg: &SemanticConfig) -> Result<IndexStats> {
    ensure_local(cfg)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .context("cannot build embedding client")?;
    let mut connection = open_db(cwd)?;
    let repo_map = crate::context::repo_map::load(cwd);
    let mut stats = IndexStats {
        files: 0,
        chunks: 0,
        embedded: 0,
        reused: 0,
        skipped_files: 0,
        elapsed_ms: 0,
        model: cfg.model.clone(),
    };
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut candidates: Vec<(String, PathBuf)> = Vec::new();
    for entry in WalkBuilder::new(cwd)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .build()
        .flatten()
    {
        if candidates.len() >= cfg.max_files.max(1) {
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
        }) || path.to_string_lossy().contains(".palicode/cache")
        {
            continue;
        }
        let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
            continue;
        };
        if !matches!(
            extension.to_ascii_lowercase().as_str(),
            "rs" | "ts"
                | "tsx"
                | "js"
                | "jsx"
                | "mjs"
                | "cjs"
                | "py"
                | "go"
                | "md"
                | "toml"
                | "json"
                | "yaml"
                | "yml"
        ) {
            continue;
        }
        let Ok(relative) = path.strip_prefix(cwd) else {
            continue;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        seen.insert(relative.clone());
        candidates.push((relative, path.to_path_buf()));
    }

    for (relative, absolute) in &candidates {
        if stats.chunks >= cfg.max_chunks {
            break;
        }
        let Ok(bytes) = std::fs::read(absolute) else {
            continue;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let content_hash = hash(&text);
        let previous: Option<String> = connection
            .query_row(
                "SELECT hash FROM files WHERE path=?1",
                params![relative],
                |row| row.get(0),
            )
            .ok();
        if previous.as_deref() == Some(content_hash.as_str()) {
            stats.skipped_files += 1;
            continue;
        }
        stats.files += 1;
        let chunks = chunks_for(relative, &text, cfg, repo_map.as_ref());
        let mut existing: HashMap<String, Vec<u8>> = HashMap::new();
        {
            let mut statement =
                connection.prepare("SELECT hash, vector FROM chunks WHERE path=?1")?;
            let rows = statement.query_map(params![relative], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?;
            for row in rows.flatten() {
                existing.insert(row.0, row.1);
            }
        }
        let mut updates = Vec::new();
        for chunk in chunks {
            if stats.chunks + updates.len() >= cfg.max_chunks {
                break;
            }
            let chunk_hash = hash(&chunk.text);
            let vector = if let Some(vector) = existing.get(&chunk_hash) {
                stats.reused += 1;
                vector.clone()
            } else {
                match embed(&client, cfg, &chunk.text).await {
                    Ok(vector) => {
                        stats.embedded += 1;
                        encode_vector(&vector)
                    }
                    Err(err) => {
                        return Err(err)
                            .with_context(|| format!("cannot embed chunk in {}", chunk.path));
                    }
                }
            };
            updates.push((chunk, chunk_hash, vector));
        }
        let transaction = connection.transaction()?;
        transaction.execute("DELETE FROM chunks WHERE path=?1", params![relative])?;
        for (chunk, chunk_hash, vector) in updates {
            transaction.execute(
                "INSERT OR REPLACE INTO chunks
                    (path, start_line, end_line, hash, text, vector)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    chunk.path,
                    chunk.start_line,
                    chunk.end_line,
                    chunk_hash,
                    chunk.text,
                    vector
                ],
            )?;
            stats.chunks += 1;
        }
        transaction.execute(
            "INSERT OR REPLACE INTO files (path, hash) VALUES (?1, ?2)",
            params![relative, content_hash],
        )?;
        transaction.commit()?;
    }
    if candidates.len() < cfg.max_files {
        let existing: Vec<String> = {
            let mut statement = connection.prepare("SELECT path FROM files")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            rows.flatten().collect()
        };
        for path in existing {
            if !seen.contains(&path) {
                connection.execute("DELETE FROM chunks WHERE path=?1", params![path])?;
                connection.execute("DELETE FROM files WHERE path=?1", params![path])?;
            }
        }
    }
    connection.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('model', ?1)",
        params![cfg.model],
    )?;
    stats.chunks = connection.query_row("SELECT COUNT(*) FROM chunks", [], |row| {
        row.get::<_, i64>(0)
    })? as usize;
    Ok(stats)
}

#[derive(Debug)]
struct Chunk {
    path: String,
    start_line: u32,
    end_line: u32,
    text: String,
}

fn chunks_for(
    path: &str,
    text: &str,
    cfg: &SemanticConfig,
    map: Option<&palicode_context::RepoMap>,
) -> Vec<Chunk> {
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    if let Some(file) = map.and_then(|map| map.files.iter().find(|file| file.path == path)) {
        for symbol in file.symbols.iter().take(80) {
            let start = symbol.start_line.max(1) as usize;
            let end = symbol.end_line.max(symbol.start_line) as usize;
            if start <= lines.len() && end >= start {
                ranges.push((start, end.min(lines.len())));
            }
        }
    }
    if ranges.is_empty() {
        let size = cfg.chunk_lines.max(10);
        let mut start = 1usize;
        while start <= lines.len() {
            let end = (start + size - 1).min(lines.len());
            ranges.push((start, end));
            start = end + 1;
        }
    }
    ranges
        .into_iter()
        .filter_map(|(start, end)| {
            let text = lines[start - 1..end].join("\n");
            if text.trim().is_empty() {
                return None;
            }
            Some(Chunk {
                path: path.to_string(),
                start_line: start as u32,
                end_line: end as u32,
                text,
            })
        })
        .collect()
}

/// Hybrid search: semantic neighbors plus keyword hits, deduped and budgeted.
pub async fn search(
    cwd: &Path,
    cfg: &SemanticConfig,
    retrieval: &RetrievalConfig,
    query: &str,
) -> Result<Vec<Hit>> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    ensure_local(cfg)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .context("cannot build embedding client")?;
    let connection = open_db(cwd)?;
    let mut hits: HashMap<String, Hit> = HashMap::new();
    if cfg.enabled
        && let Ok(query_vector) = embed(&client, cfg, query).await
    {
        let mut statement =
            connection.prepare("SELECT path, start_line, end_line, text, vector FROM chunks")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, u32>(1)?,
                row.get::<_, u32>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Vec<u8>>(4)?,
            ))
        })?;
        let mut scored = Vec::new();
        for row in rows.flatten() {
            let (path, start, end, text, bytes) = row;
            let vector = decode_vector(&bytes);
            if vector.len() != query_vector.len() {
                continue;
            }
            let score = cosine(&query_vector, &vector);
            if score > 0.15 {
                scored.push((score, path, start, end, text));
            }
        }
        scored.sort_by(|left, right| right.0.total_cmp(&left.0));
        for (score, path, start, end, text) in scored.into_iter().take(retrieval.top_k * 3) {
            let key = format!("{path}:{start}");
            hits.insert(
                key,
                Hit {
                    path,
                    start_line: start,
                    end_line: end,
                    score,
                    snippet: text,
                },
            );
        }
    }
    for hit in keyword_search(cwd, query, retrieval.top_k * 2) {
        let key = format!("{}:{}", hit.path, hit.start_line);
        hits.entry(key)
            .and_modify(|existing| existing.score += 0.5)
            .or_insert(hit);
    }
    let mut hits: Vec<Hit> = hits.into_values().collect();
    hits.sort_by(|left, right| right.score.total_cmp(&left.score));
    let mut budget = retrieval.budget_tokens.max(200) as u64;
    let mut selected = Vec::new();
    for mut hit in hits {
        let tokens = crate::token::estimate_tokens(&hit.snippet);
        if tokens > budget {
            hit.snippet = truncate_tokens(&hit.snippet, budget as usize);
        }
        let tokens = crate::token::estimate_tokens(&hit.snippet);
        if tokens > budget && !selected.is_empty() {
            break;
        }
        budget = budget.saturating_sub(tokens);
        selected.push(hit);
        if selected.len() >= retrieval.top_k.max(1) {
            break;
        }
    }
    Ok(selected)
}

/// Bounded keyword search used as the non-semantic fallback.
pub fn keyword_search(cwd: &Path, query: &str, limit: usize) -> Vec<Hit> {
    let needle = query.to_ascii_lowercase();
    let mut hits = Vec::new();
    let mut scanned = 0usize;
    for entry in WalkBuilder::new(cwd)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .build()
        .flatten()
    {
        if hits.len() >= limit || scanned >= 2_000 {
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
        }) || path.to_string_lossy().contains(".palicode/cache")
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        scanned += 1;
        let Ok(relative) = path.strip_prefix(cwd) else {
            continue;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        let mut per_file = 0usize;
        for (index, line) in text.lines().enumerate() {
            if per_file >= 5 {
                break;
            }
            if line.to_ascii_lowercase().contains(&needle) {
                hits.push(Hit {
                    path: relative.clone(),
                    start_line: index as u32 + 1,
                    end_line: index as u32 + 1,
                    score: 0.5,
                    snippet: text
                        .lines()
                        .skip(index.saturating_sub(2))
                        .take(5)
                        .collect::<Vec<_>>()
                        .join("\n"),
                });
                per_file += 1;
                if hits.len() >= limit {
                    break;
                }
            }
        }
    }
    hits
}

/// Render retrieval hits as a compact prompt section.
pub fn render_hits(hits: &[Hit]) -> String {
    if hits.is_empty() {
        return String::new();
    }
    let mut lines = vec!["<retrieved_context>".to_string()];
    for hit in hits {
        lines.push(format!(
            "## {}:{} (#{:.2})",
            hit.path, hit.start_line, hit.score
        ));
        for line in hit.snippet.lines().take(40) {
            lines.push(line.to_string());
        }
    }
    lines.push("</retrieved_context>".to_string());
    lines.join("\n")
}

pub fn status(cwd: &Path) -> Result<Status> {
    let path = db_path(cwd);
    if !path.is_file() {
        return Ok(Status {
            path: path.display().to_string(),
            chunks: 0,
            files: 0,
            model: None,
        });
    }
    let connection = open_db(cwd)?;
    let chunks = connection.query_row("SELECT COUNT(*) FROM chunks", [], |row| {
        row.get::<_, i64>(0)
    })? as usize;
    let files = connection
        .query_row("SELECT COUNT(*) FROM files", [], |row| row.get::<_, i64>(0))?
        as usize;
    let model = connection
        .query_row("SELECT value FROM meta WHERE key='model'", [], |row| {
            row.get::<_, String>(0)
        })
        .ok();
    Ok(Status {
        path: path.display().to_string(),
        chunks,
        files,
        model,
    })
}

fn open_db(cwd: &Path) -> Result<Connection> {
    let path = db_path(cwd);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let connection = Connection::open(&path)?;
    connection.execute_batch(
        r#"
        PRAGMA journal_mode=WAL;
        CREATE TABLE IF NOT EXISTS files (
            path TEXT PRIMARY KEY,
            hash TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS chunks (
            path TEXT NOT NULL,
            start_line INTEGER NOT NULL,
            end_line INTEGER NOT NULL,
            hash TEXT NOT NULL,
            text TEXT NOT NULL,
            vector BLOB NOT NULL,
            PRIMARY KEY (path, start_line)
        );
        CREATE INDEX IF NOT EXISTS idx_chunks_hash ON chunks(path, hash);
        CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        "#,
    )?;
    Ok(connection)
}

fn ensure_local(cfg: &SemanticConfig) -> Result<()> {
    if cfg.allow_remote {
        return Ok(());
    }
    let host = cfg
        .base_url
        .split("://")
        .nth(1)
        .unwrap_or(&cfg.base_url)
        .split('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    if matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1") {
        Ok(())
    } else {
        bail!(
            "refusing to send embeddings to non-local endpoint '{}'; set [semantic] allow_remote = true to opt in",
            cfg.base_url
        )
    }
}

async fn embed(client: &reqwest::Client, cfg: &SemanticConfig, text: &str) -> Result<Vec<f32>> {
    let base = cfg.base_url.trim_end_matches('/');
    let response = client
        .post(format!("{base}/api/embeddings"))
        .json(&serde_json::json!({"model": cfg.model, "prompt": text}))
        .send()
        .await
        .with_context(|| format!("cannot reach embedding endpoint {base}"))?;
    if response.status().is_success() {
        let value: serde_json::Value = response.json().await?;
        if let Some(array) = value.get("embedding").and_then(|value| value.as_array()) {
            return Ok(array
                .iter()
                .filter_map(|value| value.as_f64())
                .map(|value| value as f32)
                .collect());
        }
    }
    // Newer Ollama `/api/embed`.
    let response = client
        .post(format!("{base}/api/embed"))
        .json(&serde_json::json!({"model": cfg.model, "input": text}))
        .send()
        .await?;
    let value: serde_json::Value = response.error_for_status()?.json().await?;
    let array = value
        .get("embeddings")
        .and_then(|value| value.as_array())
        .and_then(|array| array.first())
        .and_then(|value| value.as_array())
        .context("embedding response has no vector")?;
    Ok(array
        .iter()
        .filter_map(|value| value.as_f64())
        .map(|value| value as f32)
        .collect())
}

fn hash(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn encode_vector(vector: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vector.len() * 4);
    for value in vector {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn decode_vector(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks(4)
        .filter(|chunk| chunk.len() == 4)
        .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect()
}

fn cosine(left: &[f32], right: &[f32]) -> f32 {
    let mut dot = 0.0;
    let mut left_norm = 0.0;
    let mut right_norm = 0.0;
    for (a, b) in left.iter().zip(right) {
        dot += a * b;
        left_norm += a * a;
        right_norm += b * b;
    }
    if left_norm == 0.0 || right_norm == 0.0 {
        return 0.0;
    }
    dot / (left_norm.sqrt() * right_norm.sqrt())
}

fn truncate_tokens(text: &str, budget: usize) -> String {
    let chars = budget.saturating_mul(4);
    if text.chars().count() <= chars {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(chars).collect();
    truncated.push_str("\n… (truncated)");
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn refuses_remote_endpoints_by_default() {
        let mut cfg = SemanticConfig {
            base_url: "https://api.example.com".to_string(),
            ..SemanticConfig::default()
        };
        assert!(ensure_local(&cfg).is_err());
        cfg.allow_remote = true;
        assert!(ensure_local(&cfg).is_ok());
    }

    #[test]
    fn chunks_files_by_symbols_or_windows() {
        let text = (1..=200)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let cfg = SemanticConfig {
            chunk_lines: 40,
            ..SemanticConfig::default()
        };
        let chunks = chunks_for("a.txt", &text, &cfg, None);
        assert!(chunks.len() >= 5);
        assert_eq!(chunks[0].start_line, 1);
        assert_eq!(chunks[0].end_line, 40);
    }

    #[test]
    fn vector_round_trip() {
        let vector = vec![0.1f32, -2.0, 3.5];
        let decoded = decode_vector(&encode_vector(&vector));
        assert_eq!(decoded, vector);
    }

    #[test]
    fn keyword_hits_find_lines() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            "fn main() {\n    let needle = 1;\n}\n",
        )
        .unwrap();
        let hits = keyword_search(dir.path(), "needle", 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "lib.rs");
        assert_eq!(hits[0].start_line, 2);
    }
}
