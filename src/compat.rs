//! Discovery of Claude Code, Grok Build, and Cursor compatibility content.
//!
//! Project-level compatibility content is only loaded after the workspace is
//! trusted, exactly like `.palicode/` content. User-level directories live in
//! the user's home and are always available.

use std::path::{Path, PathBuf};

const COMPAT_DOT_DIRS: [&str; 4] = [".claude", ".grok", ".agents", ".cursor"];

/// User-level compatibility directories, least-authoritative first.
pub fn user_dirs(subdir: &str) -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    COMPAT_DOT_DIRS
        .iter()
        .map(|base| home.join(base).join(subdir))
        .collect()
}

/// Project-level compatibility directories, least-authoritative first.
pub fn project_dirs(cwd: &Path, subdir: &str) -> Vec<PathBuf> {
    COMPAT_DOT_DIRS
        .iter()
        .map(|base| cwd.join(base).join(subdir))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn includes_the_known_compat_roots() {
        let dirs = project_dirs(Path::new("/work/repo"), "skills");
        let text = dirs
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        for base in [".claude", ".grok", ".agents", ".cursor"] {
            assert!(text.contains(base), "missing {base}: {text}");
        }
    }
}
