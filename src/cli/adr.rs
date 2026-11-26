//! `palicode adr` — architecture decision records.

use anyhow::Result;
use clap::Subcommand;
use std::path::Path;

#[derive(Debug, Subcommand)]
pub enum AdrAction {
    /// Create a new decision record
    New {
        #[arg(value_name = "TITLE", trailing_var_arg = true)]
        title: Vec<String>,
    },
    /// List decisions
    List,
    /// Show one record by number or slug
    Show { id: String },
    /// Search titles and bodies
    Search {
        #[arg(value_name = "QUERY", trailing_var_arg = true)]
        query: Vec<String>,
    },
}

pub fn run(action: AdrAction, cwd: &Path) -> Result<i32> {
    match action {
        AdrAction::New { title } => {
            let title = title.join(" ");
            let path = crate::context::adr::create(cwd, &title)?;
            println!("created {}", path.display());
            println!("edit the Context/Decision/Consequences sections before proposing it");
            Ok(0)
        }
        AdrAction::List => {
            let adrs = crate::context::adr::list(cwd);
            if adrs.is_empty() {
                println!("No ADRs in {}", crate::context::adr::dir(cwd).display());
            }
            for adr in adrs {
                println!(
                    "{:04}  {:<10}  {:<10}  {}",
                    adr.number, adr.status, adr.date, adr.title
                );
            }
            Ok(0)
        }
        AdrAction::Show { id } => {
            let adrs = crate::context::adr::list(cwd);
            let adr = adrs.iter().find(|adr| {
                adr.number.to_string() == id.trim_start_matches('0')
                    || adr.slug == id
                    || format!("{:04}", adr.number) == id
            });
            match adr {
                Some(adr) => {
                    print!("{}", std::fs::read_to_string(&adr.path)?);
                    Ok(0)
                }
                None => {
                    anyhow::bail!("unknown ADR '{id}'")
                }
            }
        }
        AdrAction::Search { query } => {
            let query = query.join(" ");
            let adrs = crate::context::adr::search(cwd, &query);
            if adrs.is_empty() {
                println!("No decisions match '{query}'.");
            }
            for adr in adrs {
                println!("{:04}  {}  ({})", adr.number, adr.title, adr.status);
            }
            Ok(0)
        }
    }
}
