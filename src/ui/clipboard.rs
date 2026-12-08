//! System clipboard helpers.
//!
//! The TUI captures mouse events, so the terminal's native drag selection is
//! unavailable. Copying through `wl-copy`/`xclip`/`pbcopy`/`clip` gives the
//! selection a real clipboard entry; `copy_text` falls back to OSC 52 when no
//! helper is installed.

use std::io::Write;
use std::process::{Command, Stdio};

/// Write `text` to the system clipboard. Returns the helper that succeeded.
pub fn copy(text: &str) -> Option<&'static str> {
    for (program, args) in candidates() {
        if try_helper(program, args, text) {
            return Some(program);
        }
    }
    None
}

fn try_helper(program: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    matches!(child.wait(), Ok(status) if status.success())
}

fn candidates() -> Vec<(&'static str, &'static [&'static str])> {
    #[cfg(target_os = "macos")]
    {
        vec![("pbcopy", &[][..])]
    }
    #[cfg(target_os = "windows")]
    {
        vec![("clip", &[][..])]
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut helpers = Vec::new();
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            helpers.push(("wl-copy", &[][..]));
        }
        helpers.push(("xclip", &["-selection", "clipboard"][..]));
        helpers.push(("xsel", &["--clipboard", "--input"][..]));
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            helpers.push(("wl-copy", &[][..]));
        }
        if std::env::var_os("WSL_DISTRO_NAME").is_some() {
            helpers.push(("clip.exe", &[][..]));
        }
        helpers
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn unix_helpers_cover_wayland_and_x11() {
        let names: Vec<&str> = candidates().iter().map(|(name, _)| *name).collect();
        assert!(names.contains(&"wl-copy"));
        assert!(names.contains(&"xclip"));
        assert!(names.contains(&"xsel"));
    }
}
