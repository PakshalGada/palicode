//! Throwaway git worktrees for isolated subagents.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Worktree {
    repo: PathBuf,
    path: PathBuf,
    removed: bool,
    kept: bool,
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
            kept: false,
        })
    }

    /// Open an existing worktree created under the palicode worktree root.
    pub fn open(path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .with_context(|| format!("cannot resolve {}", path.display()))?;
        let output = Command::new("git")
            .arg("-C")
            .arg(&path)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .context("cannot inspect worktrees")?;
        if !output.status.success() {
            bail!("{} is not a git worktree", path.display());
        }
        let listing = String::from_utf8_lossy(&output.stdout);
        let mut repo = None;
        let mut found = false;
        for line in listing.lines() {
            if let Some(value) = line.strip_prefix("worktree ") {
                let value = PathBuf::from(value.trim());
                if repo.is_none() {
                    repo = Some(value.clone());
                }
                if value == path {
                    found = true;
                }
            }
        }
        let repo = repo.context("cannot determine the main worktree")?;
        if !found {
            bail!("{} is not a registered worktree", path.display());
        }
        Ok(Self {
            repo,
            path,
            removed: false,
            kept: true,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn repo(&self) -> &Path {
        &self.repo
    }

    /// Preserve this worktree after the handle is dropped so it can be
    /// inspected or applied later.
    pub fn keep(&mut self) {
        self.kept = true;
    }

    /// Unified binary diff of all changes relative to HEAD, including new
    /// untracked files.
    pub fn diff(&self) -> Result<String> {
        let add = Command::new("git")
            .arg("-C")
            .arg(&self.path)
            .args(["add", "-A"])
            .output()
            .context("cannot stage worktree changes")?;
        if !add.status.success() {
            bail!(
                "git add failed: {}",
                String::from_utf8_lossy(&add.stderr).trim()
            );
        }
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.path)
            .args(["diff", "--cached", "HEAD", "--binary"])
            .output()
            .context("cannot diff worktree")?;
        if !output.status.success() {
            bail!(
                "git diff failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let diff = String::from_utf8_lossy(&output.stdout).to_string();
        if diff.trim().is_empty() {
            bail!("worktree has no changes to apply");
        }
        Ok(diff)
    }

    /// Apply this worktree's changes to the main tree with `git apply --3way`.
    pub fn apply(&self) -> Result<()> {
        let status = Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(["status", "--porcelain", "--untracked-files=no"])
            .output()
            .context("cannot inspect the main worktree")?;
        if !status.status.success() {
            bail!("cannot inspect the main worktree");
        }
        if !String::from_utf8_lossy(&status.stdout).trim().is_empty() {
            bail!("main worktree has tracked changes; commit or stash them before applying");
        }
        let diff = self.diff()?;
        let mut child = Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(["apply", "--3way", "--whitespace=nowarn", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .context("cannot run git apply")?;
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            stdin
                .write_all(diff.as_bytes())
                .context("cannot write worktree diff")?;
        }
        let output = child
            .wait_with_output()
            .context("cannot wait for git apply")?;
        if !output.status.success() {
            bail!(
                "git apply failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    /// Remove the worktree even if it was kept.
    pub fn remove(&mut self) {
        self.kept = false;
        self.cleanup();
    }

    pub fn cleanup(&mut self) {
        if self.removed || self.kept {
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

/// Worktrees created under the palicode worktree root.
pub fn list() -> Result<Vec<PathBuf>> {
    let root = worktree_root()?;
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Ok(Vec::new());
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && path.join(".git").exists())
        .collect();
    paths.sort();
    Ok(paths)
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

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn applies_a_worktree_diff_to_the_main_tree() {
        let _guard = ENV_LOCK.lock().unwrap();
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
        for (key, value) in [("user.email", "test@example.com"), ("user.name", "Test")] {
            let _ = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["config", key, value])
                .status();
        }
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
        let mut worktree = Worktree::create(&repo, "apply-test").unwrap();
        worktree.keep();
        std::fs::write(worktree.path().join("agent.txt"), "agent\n").unwrap();
        let diff = worktree.diff().unwrap();
        assert!(diff.contains("agent.txt"));
        worktree.apply().unwrap();
        assert!(repo.join("agent.txt").exists());
        worktree.remove();
        unsafe { std::env::remove_var("PALICODE_WORKTREE_DIR") };
    }

    #[test]
    fn creates_and_cleans_up_without_touching_main_tree() {
        let _guard = ENV_LOCK.lock().unwrap();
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
