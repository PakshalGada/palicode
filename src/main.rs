//! palicode - minimal, shortcut-driven terminal coding agent.

use palicode::cli;
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    palicode::trace::init();
    match cli::run().await {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}
