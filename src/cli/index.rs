//! `palicode index ...` wrapper around the sibling `palicode-index` binary.

use anyhow::{Context, Result};
use std::process::Command;

pub fn run(args: &[String]) -> Result<i32> {
    let binary_name = if cfg!(windows) {
        "palicode-index.exe"
    } else {
        "palicode-index"
    };
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|parent| parent.join(binary_name)));
    let mut command = match sibling {
        Some(path) if path.is_file() => Command::new(path),
        _ => Command::new(binary_name),
    };
    let status = command.args(args).status().with_context(|| {
        "palicode-index is not installed next to palicode and was not found on PATH; \
         build it with `cargo build --release -p palicode-index`"
    })?;
    Ok(status.code().unwrap_or(1))
}
