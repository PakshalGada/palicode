//! `palicode semantic` — index and query the local semantic store.

use crate::config::Config;
use anyhow::Result;
use clap::Subcommand;

#[derive(Debug, Subcommand)]
pub enum SemanticAction {
    /// Build or incrementally refresh the local index
    Index {
        #[arg(long)]
        json: bool,
    },
    /// Show index size and model
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Hybrid semantic + keyword search
    Search {
        #[arg(value_name = "QUERY", trailing_var_arg = true)]
        query: Vec<String>,
        #[arg(long)]
        json: bool,
        #[arg(long, value_name = "N")]
        budget: Option<usize>,
    },
}

pub async fn run(action: SemanticAction, config: &Config, cwd: &std::path::Path) -> Result<i32> {
    match action {
        SemanticAction::Index { json } => {
            let stats = crate::context::semantic::index(cwd, &config.semantic).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&stats)?);
            } else {
                println!(
                    "indexed {} files / {} chunks in {} ms ({} embedded, {} reused, {} unchanged files)",
                    stats.files,
                    stats.chunks,
                    stats.elapsed_ms,
                    stats.embedded,
                    stats.reused,
                    stats.skipped_files
                );
                println!("db: {}", crate::context::semantic::db_path(cwd).display());
            }
            Ok(0)
        }
        SemanticAction::Status { json } => {
            let status = crate::context::semantic::status(cwd)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                println!("db: {}", status.path);
                println!("files: {}", status.files);
                println!("chunks: {}", status.chunks);
                println!(
                    "model: {}",
                    status.model.as_deref().unwrap_or("(not built)")
                );
            }
            Ok(0)
        }
        SemanticAction::Search {
            query,
            json,
            budget,
        } => {
            let query = query.join(" ");
            if query.trim().is_empty() {
                anyhow::bail!("search requires a query");
            }
            let mut retrieval = config.retrieval.clone();
            if let Some(budget) = budget {
                retrieval.budget_tokens = budget;
            }
            let hits =
                crate::context::semantic::search(cwd, &config.semantic, &retrieval, &query).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&hits)?);
            } else if hits.is_empty() {
                println!("no matches");
            } else {
                for hit in hits {
                    println!("{} (score {:.2})", hit.location(), hit.score);
                    for line in hit.snippet.lines().take(8) {
                        println!("  {line}");
                    }
                }
            }
            Ok(0)
        }
    }
}
