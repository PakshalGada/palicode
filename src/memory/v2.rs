//! Inspectable, file-based cross-session memory.
//!
//! Layout:
//! ```text
//! <root>/topics/*.md
//! <root>/observations/_inbox/*.md
//! <root>/MEMORY.md
//! ```
//!
//! Global memory lives in the platform data directory; workspace memory lives
//! under `.palicode/memory`. Everything is plain Markdown and never leaves the
//! machine.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Global,
    Workspace,
}

impl Scope {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "global" | "user" => Some(Self::Global),
            "workspace" | "project" | "repo" => Some(Self::Workspace),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Observation {
    pub path: PathBuf,
    pub content: String,
}

#[derive(Debug, Clone, Default)]
pub struct DreamReport {
    pub processed: usize,
    pub topics: usize,
    pub archived: usize,
}

pub fn root(cwd: &Path, scope: Scope) -> Result<PathBuf> {
    match scope {
        Scope::Workspace => Ok(cwd.join(".palicode").join("memory")),
        Scope::Global => {
            let base = dirs::data_local_dir().context("cannot determine data directory")?;
            Ok(base
                .join(crate::config::APP_NAME)
                .join("memory")
                .join("global"))
        }
    }
}

fn ensure_layout(root: &Path) -> Result<()> {
    for dir in ["topics", "observations/_inbox", "observations/_archive"] {
        std::fs::create_dir_all(root.join(dir))
            .with_context(|| format!("cannot create {}", root.join(dir).display()))?;
    }
    Ok(())
}

/// Add one durable note to the inbox and refresh the index.
pub fn remember(cwd: &Path, scope: Scope, note: &str) -> Result<PathBuf> {
    let note = note.trim();
    if note.is_empty() {
        bail!("memory note must not be empty");
    }
    let root = root(cwd, scope)?;
    ensure_layout(&root)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let path = root
        .join("observations")
        .join("_inbox")
        .join(format!("{stamp}.md"));
    let body = format!(
        "---\ncreated: {stamp}\nscope: {}\nsource: manual\n---\n{}\n",
        match scope {
            Scope::Global => "global",
            Scope::Workspace => "workspace",
        },
        note
    );
    std::fs::write(&path, body).with_context(|| format!("cannot write {}", path.display()))?;
    rebuild_index(&root)?;
    Ok(path)
}

pub fn observations(cwd: &Path, scope: Scope) -> Result<Vec<Observation>> {
    let root = root(cwd, scope)?;
    let inbox = root.join("observations").join("_inbox");
    let Ok(entries) = std::fs::read_dir(&inbox) else {
        return Ok(Vec::new());
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .collect();
    paths.sort();
    let mut out = Vec::new();
    for path in paths {
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        out.push(Observation { path, content });
    }
    Ok(out)
}

/// Consolidate inbox observations into `topics/observations.md`, archive the
/// inputs, and rebuild the index.
pub fn dream(cwd: &Path, scope: Scope) -> Result<DreamReport> {
    let root = root(cwd, scope)?;
    ensure_layout(&root)?;
    let pending = observations(cwd, scope)?;
    if pending.is_empty() {
        return Ok(DreamReport::default());
    }
    let topic = root.join("topics").join("observations.md");
    let mut text = std::fs::read_to_string(&topic).unwrap_or_else(|_| {
        "# Observations\n\nConsolidated durable facts from `/dream`.\n".to_string()
    });
    let mut report = DreamReport::default();
    let archive = root.join("observations").join("_archive");
    for observation in &pending {
        let note = strip_frontmatter(&observation.content).trim();
        if note.is_empty() {
            continue;
        }
        text.push_str(&format!("\n## Note\n\n{note}\n"));
        let name = observation
            .path
            .file_name()
            .map(|name| name.to_owned())
            .unwrap_or_else(|| std::ffi::OsString::from("observation.md"));
        let target = archive.join(name);
        if std::fs::rename(&observation.path, &target).is_ok() {
            report.archived += 1;
        }
        report.processed += 1;
    }
    std::fs::write(&topic, text).with_context(|| format!("cannot write {}", topic.display()))?;
    rebuild_index(&root)?;
    report.topics = 1;
    Ok(report)
}

/// Read the global and workspace indexes for the system prompt.
pub fn render_prompt(cwd: &Path) -> Option<String> {
    let mut sections = Vec::new();
    for scope in [Scope::Global, Scope::Workspace] {
        let Ok(root) = root(cwd, scope) else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(root.join("MEMORY.md")) else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let mut limited: String = text.chars().take(8_000).collect();
        if let Ok(inbox) = observations(cwd, scope) {
            for observation in inbox.iter().take(20) {
                let note = strip_frontmatter(&observation.content).trim();
                if note.is_empty() {
                    continue;
                }
                let remaining = 8_000usize.saturating_sub(limited.chars().count());
                if remaining == 0 {
                    break;
                }
                limited.push_str("\n\n");
                limited.extend(note.chars().take(remaining.min(1_000)));
            }
        }
        sections.push(format!(
            "### {} memory\n{limited}",
            match scope {
                Scope::Global => "global",
                Scope::Workspace => "workspace",
            }
        ));
    }
    (!sections.is_empty()).then(|| {
        format!(
            "<durable-memory>\nThese are durable notes from earlier sessions. Read topic files when relevant.\n{}\n</durable-memory>",
            sections.join("\n\n")
        )
    })
}

pub fn rebuild_index(root: &Path) -> Result<()> {
    ensure_layout(root)?;
    let mut lines = vec![
        "# Memory".to_string(),
        String::new(),
        "Generated index. Topics are read on demand.".to_string(),
        String::new(),
        "## Topics".to_string(),
    ];
    let topics = root.join("topics");
    if let Ok(entries) = std::fs::read_dir(&topics) {
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
            .collect();
        paths.sort();
        for path in paths {
            if let Some(name) = path.file_stem().and_then(|name| name.to_str()) {
                lines.push(format!("- [{name}](topics/{name}.md)"));
            }
        }
    }
    let inbox = observations_from_root(root);
    if !inbox.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "## Inbox\n\n{} observation(s) awaiting `/dream`.",
            inbox.len()
        ));
    }
    std::fs::write(root.join("MEMORY.md"), lines.join("\n") + "\n")
        .with_context(|| format!("cannot write {}", root.join("MEMORY.md").display()))?;
    Ok(())
}

fn observations_from_root(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root.join("observations").join("_inbox")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .collect()
}

fn strip_frontmatter(text: &str) -> &str {
    if let Some(rest) = text.strip_prefix("---")
        && let Some(end) = rest.find("\n---")
    {
        return &rest[end + 4..];
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn remembers_and_renders_a_workspace_note() {
        let dir = tempdir().unwrap();
        remember(
            dir.path(),
            Scope::Workspace,
            "The release command is `cargo run -- release`.",
        )
        .unwrap();
        let prompt = render_prompt(dir.path()).unwrap();
        assert!(prompt.contains("durable-memory"));
        assert!(prompt.contains("cargo run -- release"));
        assert_eq!(observations(dir.path(), Scope::Workspace).unwrap().len(), 1);
    }

    #[test]
    fn dream_consolidates_and_archives_observations() {
        let dir = tempdir().unwrap();
        remember(dir.path(), Scope::Workspace, "Use rustfmt.").unwrap();
        remember(dir.path(), Scope::Workspace, "Run tests with cargo test.").unwrap();
        let report = dream(dir.path(), Scope::Workspace).unwrap();
        assert_eq!(report.processed, 2);
        assert_eq!(observations(dir.path(), Scope::Workspace).unwrap().len(), 0);
        let topic =
            std::fs::read_to_string(dir.path().join(".palicode/memory/topics/observations.md"))
                .unwrap();
        assert!(topic.contains("Use rustfmt."));
        assert!(topic.contains("cargo test"));
    }
}
