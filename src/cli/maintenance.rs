//! Data retention and `palicode purge` / `palicode cleanup`.

use anyhow::{Context, Result, bail};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub fn purge(yes: bool, all: bool) -> Result<()> {
    if !yes {
        if !std::io::stdin().is_terminal() {
            bail!("refusing to purge without --yes in a non-interactive run");
        }
        print!(
            "Delete palicode state, cache, transcripts, and tool output{}? [y/N] ",
            if all { ", config, and credentials" } else { "" }
        );
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("cancelled");
            return Ok(());
        }
    }
    let mut removed = Vec::new();
    for path in data_paths() {
        if remove_path(&path)? {
            removed.push(path);
        }
    }
    if let Ok(db) = crate::state::default_path()
        && remove_path(&db)?
    {
        removed.push(db);
    }
    if all && let Some(base) = dirs::config_dir() {
        for path in [
            base.join(crate::config::APP_NAME),
            base.join(crate::config::APP_NAME).join("credentials.toml"),
        ] {
            if remove_path(&path)? {
                removed.push(path);
            }
        }
    }
    if removed.is_empty() {
        println!("nothing to purge");
    } else {
        for path in removed {
            println!("removed {}", path.display());
        }
    }
    Ok(())
}

pub fn cleanup(days: u64) -> Result<()> {
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(days.saturating_mul(86_400)))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let cutoff_epoch = cutoff
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);

    let mut sessions = 0;
    if let Ok(store) = crate::state::StateStore::open() {
        sessions = store.purge_sessions_before(cutoff_epoch)?;
    }
    let mut files = 0;
    for path in data_paths().into_iter().chain(cache_paths()) {
        files += remove_old_files(&path, cutoff)?;
    }
    println!("removed {sessions} old session(s) and {files} old file(s) (retention: {days} days)");
    Ok(())
}

fn data_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(base) = dirs::data_local_dir() {
        let root = base.join(crate::config::APP_NAME);
        paths.push(root.join("tool-results"));
        paths.push(root.join("agents"));
        paths.push(root.join("worktrees"));
        paths.push(root.join("shell-snapshots"));
    }
    paths
}

fn cache_paths() -> Vec<PathBuf> {
    dirs::cache_dir()
        .map(|base| vec![base.join(crate::config::APP_NAME)])
        .unwrap_or_default()
}

fn remove_path(path: &Path) -> Result<bool> {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return Ok(false);
    };
    if metadata.is_dir() {
        std::fs::remove_dir_all(path)
            .with_context(|| format!("cannot remove {}", path.display()))?;
    } else {
        std::fs::remove_file(path).with_context(|| format!("cannot remove {}", path.display()))?;
    }
    Ok(true)
}

fn remove_old_files(root: &Path, cutoff: SystemTime) -> Result<usize> {
    let mut removed = 0;
    let Ok(entries) = std::fs::read_dir(root) else {
        return Ok(0);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            removed += remove_old_files(&path, cutoff)?;
            let _ = std::fs::remove_dir(&path);
            continue;
        }
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.ends_with(".db") || name.ends_with(".db-wal") || name.ends_with(".db-shm")
            })
        {
            continue;
        }
        if metadata
            .modified()
            .map(|modified| modified < cutoff)
            .unwrap_or(false)
            && std::fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn removes_only_old_files() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("old.txt"), "x").unwrap();
        std::fs::write(dir.path().join("new.txt"), "x").unwrap();
        let old = SystemTime::now() - Duration::from_secs(10 * 86_400);
        let file = std::fs::File::options()
            .write(true)
            .open(dir.path().join("old.txt"))
            .unwrap();
        file.set_modified(old).unwrap();
        let removed =
            remove_old_files(dir.path(), SystemTime::now() - Duration::from_secs(86_400)).unwrap();
        assert_eq!(removed, 1);
        assert!(!dir.path().join("old.txt").exists());
        assert!(dir.path().join("new.txt").exists());
    }
}
