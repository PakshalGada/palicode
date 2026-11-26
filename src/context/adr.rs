//! Architecture decision records under `.palicode/adr/`.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Adr {
    pub number: u32,
    pub slug: String,
    pub title: String,
    pub status: String,
    pub date: String,
    pub commit: Option<String>,
    pub path: PathBuf,
    pub body: String,
}

pub fn dir(cwd: &Path) -> PathBuf {
    cwd.join(".palicode").join("adr")
}

pub fn list(cwd: &Path) -> Vec<Adr> {
    let Ok(entries) = std::fs::read_dir(dir(cwd)) else {
        return Vec::new();
    };
    let mut adrs: Vec<Adr> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("md") {
                return None;
            }
            parse(&path).ok()
        })
        .collect();
    adrs.sort_by_key(|adr| adr.number);
    adrs
}

pub fn search(cwd: &Path, query: &str) -> Vec<Adr> {
    let query = query.to_ascii_lowercase();
    list(cwd)
        .into_iter()
        .filter(|adr| {
            adr.title.to_ascii_lowercase().contains(&query)
                || adr.body.to_ascii_lowercase().contains(&query)
        })
        .collect()
}

pub fn prompt_index(cwd: &Path) -> String {
    let adrs = list(cwd);
    if adrs.is_empty() {
        return String::new();
    }
    let mut lines = vec!["<decisions>".to_string()];
    for adr in adrs.iter().take(30) {
        lines.push(format!(
            "- ADR {:04} [{}]: {}",
            adr.number, adr.status, adr.title
        ));
    }
    lines.push("Read `.palicode/adr/` before making architectural changes.".to_string());
    lines.push("</decisions>".to_string());
    lines.join("\n")
}

pub fn create(cwd: &Path, title: &str) -> Result<PathBuf> {
    let title = title.trim();
    if title.is_empty() {
        anyhow::bail!("title must not be empty");
    }
    let adrs = list(cwd);
    let number = adrs.last().map(|adr| adr.number + 1).unwrap_or(1);
    let slug = slug(title);
    let dir = dir(cwd);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{number:04}-{slug}.md"));
    let commit = head(cwd);
    let date = crate::cli::release::today_public();
    let body = format!(
        "---\ntitle: {title}\nstatus: proposed\ndate: {date}\ncommit: {}\n---\n\n# {title}\n\n## Context\n\nWhy is this decision needed?\n\n## Decision\n\nWhat are we doing?\n\n## Consequences\n\nWhat becomes easier or harder?\n",
        commit.as_deref().unwrap_or("")
    );
    std::fs::write(&path, body).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(path)
}

fn parse(path: &Path) -> Result<Adr> {
    let text = std::fs::read_to_string(path)?;
    let (front, body) = split_frontmatter(&text);
    let mut title = None;
    let mut status = "proposed".to_string();
    let mut date = String::new();
    let mut commit = None;
    for line in front.unwrap_or("").lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().trim_matches('"').to_string();
        match key.trim().to_ascii_lowercase().as_str() {
            "title" => title = Some(value),
            "status" => status = value,
            "date" => date = value,
            "commit" if !value.is_empty() => commit = Some(value),
            _ => {}
        }
    }
    let file_name = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("0000-untitled");
    let (number, slug) = file_name
        .split_once('-')
        .map(|(number, slug)| (number.parse::<u32>().unwrap_or(0), slug.to_string()))
        .unwrap_or((0, file_name.to_string()));
    let title = title.unwrap_or_else(|| slug.replace('-', " "));
    Ok(Adr {
        number,
        slug,
        title,
        status,
        date,
        commit,
        path: path.to_path_buf(),
        body: body.trim().to_string(),
    })
}

fn head(cwd: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn slug(title: &str) -> String {
    title
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|ch| if ch.is_alphanumeric() { ch } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

fn split_frontmatter(text: &str) -> (Option<&str>, &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if let Some(rest) = text.strip_prefix("---")
        && let Some(end) = rest.find("\n---")
    {
        return (
            Some(rest[..end].trim_start_matches(['\r', '\n'])),
            rest[end + 4..].trim_start_matches(['\r', '\n']),
        );
    }
    (None, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn creates_lists_and_searches_decisions() {
        let dir = tempdir().unwrap();
        let first = create(dir.path(), "Use SQLite for state").unwrap();
        let second = create(dir.path(), "Adopt tree-sitter").unwrap();
        assert!(first.is_file());
        assert!(second.is_file());
        let adrs = list(dir.path());
        assert_eq!(adrs.len(), 2);
        assert_eq!(adrs[0].number, 1);
        assert_eq!(adrs[1].title, "Adopt tree-sitter");
        assert_eq!(search(dir.path(), "sqlite").len(), 1);
        assert!(prompt_index(dir.path()).contains("ADR 0001"));
    }
}
