//! Read-before-edit tracking and staleness checks.
//!
//! Tools record the raw content hash of each file they read. Mutating tools
//! require a matching snapshot; if the file changed on disk in between, the
//! edit is rejected so the model cannot overwrite unseen changes.

use anyhow::{Result, bail};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileSnapshot {
    hash: u64,
    len: u64,
    modified: Option<SystemTime>,
}

#[derive(Debug, Clone, Default)]
pub struct FileStateCache {
    files: HashMap<PathBuf, FileSnapshot>,
}

impl FileStateCache {
    pub fn snapshot(bytes: &[u8]) -> FileSnapshot {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        FileSnapshot {
            hash: hasher.finish(),
            len: bytes.len() as u64,
            modified: None,
        }
    }

    pub fn record(&mut self, path: &Path, bytes: &[u8]) {
        let mut snapshot = Self::snapshot(bytes);
        snapshot.modified = std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok();
        self.files.insert(path.to_path_buf(), snapshot);
    }

    pub fn remove(&mut self, path: &Path) {
        self.files.remove(path);
    }

    /// Require that `path` was read and still has the same contents.
    pub fn require_read(&self, path: &Path, display: &str, bytes: &[u8]) -> Result<()> {
        let Some(previous) = self.files.get(path) else {
            bail!(
                "{display} must be read with read_file before editing (read-before-edit is enforced)"
            );
        };
        let current = Self::snapshot(bytes);
        if previous.hash != current.hash || previous.len != current.len {
            bail!(
                "stale edit rejected: {display} changed on disk since it was read; re-read it before editing"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn rejects_unread_and_stale_files() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "one").unwrap();
        let mut cache = FileStateCache::default();
        assert!(cache.require_read(&path, "a.txt", b"one").is_err());
        cache.record(&path, b"one");
        assert!(cache.require_read(&path, "a.txt", b"one").is_ok());
        assert!(cache.require_read(&path, "a.txt", b"two").is_err());
    }
}
