//! File history: per-turn snapshots taken before a file is first mutated.
//!
//! Mutating tools call [`FileHistory::note_mutation`] right before their
//! first write of a file in a turn, passing the bytes currently on disk
//! (`None` when the file did not exist and is about to be created). The
//! snapshot powers `/rewind`: it restores the original bytes, deletes files
//! that were created, and recreates files that were deleted.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const MAX_TURNS: usize = 10;

/// `None` bytes mean "the file did not exist before this turn".
type Snapshot = HashMap<PathBuf, Option<Vec<u8>>>;

#[derive(Debug, Default)]
pub struct FileHistory {
    /// Turns, newest first.
    turns: Vec<Snapshot>,
    /// Snapshots produced by undo, newest first, enabling redo.
    redo: Vec<Snapshot>,
}

impl FileHistory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a new turn; old turns roll off the history and redo is cleared.
    pub fn begin_turn(&mut self) {
        self.redo.clear();
        if self.turns.len() >= MAX_TURNS {
            self.turns.pop();
        }
        self.turns.insert(0, HashMap::new());
    }

    /// Record the current state of `path` unless this turn already snapshot
    /// it. Call before the first write to the file in a turn.
    pub fn note_mutation(&mut self, path: &Path, bytes: Option<&[u8]>) {
        let Some(turn) = self.turns.first_mut() else {
            return;
        };
        turn.entry(path.to_path_buf())
            .or_insert_with(|| bytes.map(<[u8]>::to_vec));
    }

    /// Restore up to `count` turns. Returns the restored paths, or `None` when
    /// there is nothing to undo.
    pub fn undo(&mut self, count: usize) -> Result<Option<Vec<PathBuf>>> {
        let mut restored = Vec::new();
        for _ in 0..count.max(1) {
            let Some(index) = self.turns.iter().position(|turn| !turn.is_empty()) else {
                break;
            };
            let turn = self.turns.remove(index);
            let inverse = current_state(&turn);
            restore(&turn)?;
            restored.extend(turn.keys().cloned());
            self.redo.push(inverse);
        }
        if restored.is_empty() {
            Ok(None)
        } else {
            Ok(Some(restored))
        }
    }

    /// Reapply the most recently undone turn.
    pub fn redo(&mut self) -> Result<Option<Vec<PathBuf>>> {
        let Some(turn) = self.redo.pop() else {
            return Ok(None);
        };
        let inverse = current_state(&turn);
        restore(&turn)?;
        let restored: Vec<PathBuf> = turn.keys().cloned().collect();
        self.turns.insert(0, inverse);
        Ok(Some(restored))
    }

    /// Restore the most recent turn's mutations. Returns the restored paths
    /// (originals recreated, created files removed), or `None` when there is
    /// nothing to undo.
    pub fn rewind(&mut self) -> Result<Option<Vec<PathBuf>>> {
        self.undo(1)
    }

    /// Restore the last `count` turns.
    pub fn rewind_n(&mut self, count: usize) -> Result<Option<Vec<PathBuf>>> {
        self.undo(count)
    }

    #[cfg(test)]
    pub fn redo_count(&self) -> usize {
        self.redo.len()
    }

    #[cfg(test)]
    pub fn turn_count(&self) -> usize {
        self.turns.len()
    }
}

fn current_state(turn: &Snapshot) -> Snapshot {
    turn.keys()
        .map(|path| (path.clone(), std::fs::read(path).ok()))
        .collect()
}

fn restore(turn: &Snapshot) -> Result<()> {
    for (path, bytes) in turn {
        match bytes {
            Some(bytes) => {
                crate::util::fsio::write_atomic(path, bytes)
                    .with_context(|| format!("cannot restore {}", path.display()))?;
            }
            None => {
                if path.exists() {
                    std::fs::remove_file(path)
                        .with_context(|| format!("cannot remove {}", path.display()))?;
                }
            }
        }
    }
    Ok(())
}

/// Lock-free helper for tools: reads current bytes (or `None` when missing)
/// and records the snapshot. Never fails; disk races fall back to nothing.
pub fn note_mutation(history: &std::sync::Mutex<FileHistory>, path: &Path, bytes: Option<&[u8]>) {
    let bytes = match bytes {
        Some(bytes) => Some(bytes.to_vec()),
        None => std::fs::read(path).ok(),
    };
    if let Ok(mut history) = history.lock() {
        history.note_mutation(path, bytes.as_deref());
    }
}

/// Shared accessor used by `AgentSession::rewind_files`.
pub fn rewind_files(history: &std::sync::Mutex<FileHistory>) -> Result<Option<Vec<PathBuf>>> {
    let mut history = history
        .lock()
        .map_err(|_| anyhow::anyhow!("file history lock poisoned"))?;
    history.rewind()
}

/// Undo up to `count` turns.
pub fn undo_files(
    history: &std::sync::Mutex<FileHistory>,
    count: usize,
) -> Result<Option<Vec<PathBuf>>> {
    let mut history = history
        .lock()
        .map_err(|_| anyhow::anyhow!("file history lock poisoned"))?;
    history.undo(count)
}

/// Redo the most recently undone turn.
pub fn redo_files(history: &std::sync::Mutex<FileHistory>) -> Result<Option<Vec<PathBuf>>> {
    let mut history = history
        .lock()
        .map_err(|_| anyhow::anyhow!("file history lock poisoned"))?;
    history.redo()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tempfile::tempdir;

    #[test]
    fn snapshots_first_mutation_per_turn() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, b"one").unwrap();
        let mut history = FileHistory::new();
        history.begin_turn();
        history.note_mutation(&path, Some(b"one"));
        history.note_mutation(&path, Some(b"two"));
        assert_eq!(
            history.turns[0].get(&path).unwrap().as_deref(),
            Some(b"one".as_ref())
        );
    }

    #[test]
    fn begin_turn_discards_old_snapshots_after_cap() {
        let mut history = FileHistory::new();
        for _ in 0..(MAX_TURNS + 3) {
            history.begin_turn();
        }
        assert_eq!(history.turn_count(), MAX_TURNS);
    }

    #[test]
    fn rewind_restores_original_bytes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, b"original").unwrap();
        let mut history = FileHistory::new();
        history.begin_turn();
        history.note_mutation(&path, Some(b"original"));
        std::fs::write(&path, b"mutated").unwrap();
        assert_eq!(history.rewind().unwrap().unwrap(), vec![path.clone()]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
        assert!(history.rewind().unwrap().is_none());
    }

    #[test]
    fn rewind_deletes_files_created_this_turn() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("created.txt");
        let mut history = FileHistory::new();
        history.begin_turn();
        history.note_mutation(&path, None);
        std::fs::write(&path, b"new").unwrap();
        history.rewind().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn shared_history_helper_requires_a_turn() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let history = Mutex::new(FileHistory::default());
        std::fs::write(&path, b"original").unwrap();
        note_mutation(&history, &path, None);
        assert_eq!(history.lock().unwrap().turn_count(), 0);
        assert!(rewind_files(&history).unwrap().is_none());
    }

    #[test]
    fn rewind_creates_empty_file_for_new_snapshot() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let history = Mutex::new(FileHistory::default());
        std::fs::write(&path, b"").unwrap();
        history.lock().unwrap().begin_turn();
        note_mutation(&history, &path, None);
        std::fs::write(&path, b"changed").unwrap();
        let restored = rewind_files(&history).unwrap().unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn undo_and_redo_round_trip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, b"original").unwrap();
        let mut history = FileHistory::new();

        history.begin_turn();
        history.note_mutation(&path, Some(b"original"));
        std::fs::write(&path, b"one").unwrap();

        history.begin_turn();
        history.note_mutation(&path, Some(b"one"));
        std::fs::write(&path, b"two").unwrap();

        history.undo(2).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
        assert_eq!(history.redo_count(), 2);

        history.redo().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one");
        history.redo().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        assert!(history.redo().unwrap().is_none());
    }

    #[test]
    fn mutations_without_turn_are_ignored() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, b"x").unwrap();
        let mut history = FileHistory::new();
        history.note_mutation(&path, Some(b"x"));
        assert!(history.rewind().unwrap().is_none());
    }
}
