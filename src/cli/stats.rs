//! `palicode stats` — local usage, cost, and tool reliability analytics.
//!
//! Everything is read from the same SQLite database as sessions. No network
//! calls are made.

use crate::state::StateStore;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

pub struct StatsOptions {
    pub days: u64,
    pub all: bool,
    pub project: Option<PathBuf>,
    pub json: bool,
    pub full: bool,
    pub models: bool,
    pub tools: bool,
    pub cost: bool,
}

pub fn run(options: StatsOptions, cwd: &Path) -> Result<()> {
    let store = StateStore::open().context("cannot open state database")?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let since = now.saturating_sub((options.days.max(1) as i64) * 86_400);
    let project = if options.all {
        None
    } else {
        let path = options.project.as_deref().unwrap_or(cwd);
        Some(
            path.canonicalize()
                .unwrap_or_else(|_| path.to_path_buf())
                .display()
                .to_string(),
        )
    };

    let totals = store.usage_totals(since, project.as_deref())?;
    let models = store.model_usage(since, project.as_deref())?;
    let tools = store.tool_usage(since, project.as_deref())?;

    if options.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "days": options.days,
                "project": project,
                "totals": totals,
                "models": models,
                "tools": tools,
            }))?
        );
        return Ok(());
    }

    let scope = project
        .as_deref()
        .map(|path| path.to_string())
        .unwrap_or_else(|| "all projects".to_string());
    println!(
        "palicode stats · last {} day(s) · {}",
        options.days.max(1),
        scope
    );
    println!(
        "sessions {} · turns {} · tool calls {}",
        totals.sessions, totals.turns, totals.tool_calls
    );
    let cached = if totals.input_tokens + totals.cache_read_tokens > 0 {
        totals.cache_read_tokens as f64 / (totals.input_tokens + totals.cache_read_tokens) as f64
            * 100.0
    } else {
        0.0
    };
    println!(
        "cost ${:.4} · input {} · output {} · cache read {} ({cached:.0}%)",
        totals.cost_usd,
        format_tokens(totals.input_tokens),
        format_tokens(totals.output_tokens),
        format_tokens(totals.cache_read_tokens),
    );
    println!("duration {}", format_duration(totals.duration_ms));

    if options.full || options.models || models.len() > 1 {
        println!("\nmodels");
        println!(
            "{:<24} {:>6} {:>10} {:>10} {:>10}",
            "model", "turns", "input", "output", "cost"
        );
        for model in &models {
            let name = if model.provider.is_empty() {
                model.model.clone()
            } else {
                format!("{}/{}", model.provider, model.model)
            };
            println!(
                "{:<24} {:>6} {:>10} {:>10} ${:>9.4}",
                truncate(&name, 24),
                model.turns,
                format_tokens(model.input_tokens),
                format_tokens(model.output_tokens),
                model.cost_usd
            );
        }
    }

    if options.full || options.tools || !tools.is_empty() {
        println!("\ntools");
        println!(
            "{:<22} {:>6} {:>7} {:>8} {:>10}",
            "tool", "calls", "errors", "p50", "output"
        );
        for tool in &tools {
            let error_rate = if tool.calls > 0 {
                tool.errors as f64 / tool.calls as f64 * 100.0
            } else {
                0.0
            };
            println!(
                "{:<22} {:>6} {:>6.1}% {:>7}ms {:>10}",
                truncate(&tool.tool, 22),
                tool.calls,
                error_rate,
                tool.p50_ms,
                format_bytes(tool.output_bytes)
            );
        }
    }

    if options.cost && !options.full {
        // The summary already includes cost; keep the flag useful for scripts.
    }
    Ok(())
}

fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_000_000 {
        format!("{:.1}MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{:.1}KB", bytes as f64 / 1_000.0)
    } else {
        format!("{bytes}B")
    }
}

fn format_duration(ms: u64) -> String {
    let seconds = ms / 1000;
    if seconds >= 3600 {
        format!("{}h {}m", seconds / 3600, (seconds % 3600) / 60)
    } else if seconds >= 60 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

fn truncate(value: &str, width: usize) -> String {
    if value.chars().count() <= width {
        return value.to_string();
    }
    let mut out: String = value.chars().take(width.saturating_sub(1)).collect();
    out.push('…');
    out
}
