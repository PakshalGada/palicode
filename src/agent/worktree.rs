//! Throwaway git worktrees for isolated subagents.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Worktree {
    repo: PathBuf,
    path: PathBuf,
    removed: bool,
}

impl Worktree {
    pub fn create(repo: &Path, label: &str) -> Result<Self> {
        let repo = repo
            .canonicalize()
            .with_context(|| format!("cannot resolve {}", repo.display()))?;
        let check = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["rev-parse", "--is-inside-work-tree"])
            .output()
            .context("git is required for worktree-isolated agents")?;
        if !check.status.success() {
            bail!("{} is not a git worktree", repo.display());
        }
        let base = worktree_root()?;
        std::fs::create_dir_all(&base)
            .with_context(|| format!("cannot create {}", base.display()))?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let safe: String = label
            .chars()
            .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
            .collect();
        let path = base.join(format!("{safe}-{stamp}"));
        let output = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["worktree", "add", "--detach"])
            .arg(&path)
            .arg("HEAD")
            .output()
            .context("cannot create worktree")?;
        if !output.status.success() {
            bail!(
                "git worktree add failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(Self {
            repo,
            path,
            removed: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn cleanup(&mut self) {
        if self.removed {
            return;
        }
        self.removed = true;
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(["worktree", "remove", "--force"])
            .arg(&self.path)
            .output();
        if output
            .map(|output| !output.status.success())
            .unwrap_or(true)
        {
            let _ = std::fs::remove_dir_all(&self.path);
        }
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(["worktree", "prune"])
            .output();
    }
}

impl Drop for Worktree {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn worktree_root() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("PALICODE_WORKTREE_DIR") {
        return Ok(PathBuf::from(path));
    }
    let base = dirs::data_local_dir().context("cannot determine data directory")?;
    Ok(base.join(crate::config::APP_NAME).join("worktrees"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn creates_and_cleans_up_without_touching_main_tree() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let status = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["init", "-q"])
            .status();
        if !status.map(|status| status.success()).unwrap_or(false) {
            return;
        }
        let _ = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["config", "user.email", "test@example.com"])
            .status();
        let _ = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["config", "user.name", "Test"])
            .status();
        std::fs::write(repo.join("main.txt"), "main\n").unwrap();
        let _ = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["add", "."])
            .status();
        let _ = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["commit", "-qm", "init"])
            .status();

        let env = tempdir().unwrap();
        // SAFETY: the test process is single-threaded for this variable's use.
        unsafe { std::env::set_var("PALICODE_WORKTREE_DIR", env.path()) };
        let mut worktree = Worktree::create(&repo, "reviewer").unwrap();
        std::fs::write(worktree.path().join("agent.txt"), "agent\n").unwrap();
        assert!(!repo.join("agent.txt").exists());
        let path = worktree.path().to_path_buf();
        worktree.cleanup();
        assert!(!path.exists());
        assert!(repo.join("main.txt").exists());
        unsafe { std::env::remove_var("PALICODE_WORKTREE_DIR") };
    }
}
