//! Auto-memory: capture candidate project facts, deduplicate them, and merge
//! approved facts into `PALICODE.md`.
//!
//! Facts come from explicit `#` notes and from user instructions containing
//! durable language ("always", "never", "remember", "this project uses", ...).
//! Candidates are stored per project in SQLite and stay out of the system
//! prompt until merged.

use crate::state::StateStore;
use anyhow::Result;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedFact {
    pub kind: &'static str,
    pub content: String,
}

/// Normalize a fact for deduplication and stable storage.
pub fn normalize(text: &str) -> String {
    text.trim()
        .trim_start_matches(['-', '*', '#'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

/// Extract durable-looking instructions from a user prompt or note.
pub fn extract_facts(text: &str) -> Vec<CapturedFact> {
    let mut facts = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in text.split(['\n', '.', '!', '?', ';']) {
        let sentence = raw
            .trim()
            .trim_start_matches(['-', '*', '#'])
            .trim_end_matches([',', ':', ' ']);
        if sentence.len() < 8 || sentence.len() > 240 {
            continue;
        }
        let lower = sentence.to_ascii_lowercase();
        let durable = [
            "remember",
            "always ",
            "never ",
            "don't ",
            "do not ",
            "must ",
            "this project uses",
            "we use",
            "prefer ",
            "convention",
            "note that",
            "make sure",
            "from now on",
        ]
        .iter()
        .any(|trigger| lower.contains(trigger));
        if !durable {
            continue;
        }
        let normalized = normalize(sentence);
        if normalized.is_empty() || !seen.insert(normalized) {
            continue;
        }
        facts.push(CapturedFact {
            kind: "turn",
            content: sentence.to_string(),
        });
    }
    facts
}

/// A note is always a candidate (the user explicitly asked to capture it).
pub fn note_fact(note: &str) -> Option<CapturedFact> {
    let note = note.trim();
    if note.is_empty() {
        return None;
    }
    Some(CapturedFact {
        kind: "note",
        content: note.to_string(),
    })
}

/// Merge pending candidates (all, or only `ids`) into `PALICODE.md`.
pub fn merge_pending(store: &StateStore, cwd: &Path, ids: Option<&[i64]>) -> Result<Vec<String>> {
    let project = cwd.display().to_string();
    let candidates = store.list_memory_candidates(&project, Some("pending"))?;
    let mut merged = Vec::new();
    for candidate in candidates {
        if let Some(ids) = ids
            && !ids.contains(&candidate.id)
        {
            continue;
        }
        crate::memory::append_note(cwd, &candidate.content)?;
        store.set_memory_status(candidate.id, "merged")?;
        merged.push(candidate.content);
    }
    Ok(merged)
}

/// Dismiss pending candidates (all, or only `ids`).
pub fn dismiss_pending(store: &StateStore, cwd: &Path, ids: Option<&[i64]>) -> Result<usize> {
    let project = cwd.display().to_string();
    let candidates = store.list_memory_candidates(&project, Some("pending"))?;
    let mut dismissed = 0;
    for candidate in candidates {
        if let Some(ids) = ids
            && !ids.contains(&candidate.id)
        {
            continue;
        }
        store.set_memory_status(candidate.id, "dismissed")?;
        dismissed += 1;
    }
    Ok(dismissed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn merges_pending_candidates_into_palicode_md() {
        let dir = tempdir().unwrap();
        let store = StateStore::open_at(&dir.path().join("state.db")).unwrap();
        let project = dir.path().display().to_string();
        assert!(
            store
                .add_memory_candidate(&project, "note", "Always run cargo fmt", None)
                .unwrap()
        );
        assert!(
            store
                .add_memory_candidate(&project, "turn", "Use the fixture server", None)
                .unwrap()
        );
        let merged = merge_pending(&store, dir.path(), None).unwrap();
        assert_eq!(merged.len(), 2);
        let memory = std::fs::read_to_string(dir.path().join("PALICODE.md")).unwrap();
        assert!(memory.contains("Always run cargo fmt"));
        assert!(memory.contains("Use the fixture server"));
        assert_eq!(store.count_pending_memories(&project).unwrap(), 0);
    }

    #[test]
    fn dismiss_removes_candidates_without_writing_memory() {
        let dir = tempdir().unwrap();
        let store = StateStore::open_at(&dir.path().join("state.db")).unwrap();
        let project = dir.path().display().to_string();
        store
            .add_memory_candidate(&project, "note", "temporary fact", None)
            .unwrap();
        assert_eq!(dismiss_pending(&store, dir.path(), None).unwrap(), 1);
        assert!(!dir.path().join("PALICODE.md").exists());
        assert_eq!(store.count_pending_memories(&project).unwrap(), 0);
    }

    #[test]
    fn extracts_durable_instructions() {
        let facts = extract_facts(
            "Always run cargo fmt before committing. \
             The parser lives in src/parser.rs. \
             Never edit generated files.",
        );
        assert_eq!(facts.len(), 2);
        assert!(facts[0].content.contains("cargo fmt"));
        assert!(facts[1].content.contains("generated"));
        assert!(facts.iter().all(|fact| fact.kind == "turn"));
    }

    #[test]
    fn ignores_transient_requests() {
        assert!(extract_facts("please fix the failing test").is_empty());
        assert!(extract_facts("what does this function do?").is_empty());
    }

    #[test]
    fn normalization_deduplicates_bullets_and_case() {
        assert_eq!(normalize("- Always Use Rustfmt"), "always use rustfmt");
        assert_eq!(normalize("  always   use rustfmt "), "always use rustfmt");
    }

    #[test]
    fn notes_are_always_candidates() {
        let fact = note_fact("  tests use a fixture server  ").unwrap();
        assert_eq!(fact.kind, "note");
        assert_eq!(fact.content, "tests use a fixture server");
        assert!(note_fact("   ").is_none());
    }
}
