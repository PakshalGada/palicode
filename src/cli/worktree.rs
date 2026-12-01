//! `palicode worktree` — inspect, apply, and remove kept subagent worktrees.

use super::WorktreeAction;
use crate::agent::worktree::{self, Worktree};
use anyhow::Result;

pub fn run(action: WorktreeAction) -> Result<()> {
    match action {
        WorktreeAction::List => {
            let paths = worktree::list()?;
            if paths.is_empty() {
                println!("No kept worktrees.");
            } else {
                for path in paths {
                    println!("{}", path.display());
                }
            }
        }
        WorktreeAction::Apply { path } => {
            let mut tree = Worktree::open(&path)?;
            tree.apply()?;
            println!("applied {}", tree.path().display());
            tree.remove();
        }
        WorktreeAction::Remove { path } => {
            let mut tree = Worktree::open(&path)?;
            tree.remove();
            println!("removed {}", path.display());
        }
    }
    Ok(())
}
