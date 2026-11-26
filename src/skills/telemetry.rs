//! Local, opt-in skill health statistics.
//!
//! Stats are stored outside the workspace (data dir) and never leave the
//! machine. They only count invocation outcomes per skill and model.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default)]
    pub runs: u64,
    #[serde(default)]
    pub successes: u64,
    #[serde(default)]
    pub failures: u64,
    #[serde(default)]
    pub last_run: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Stats {
    #[serde(default)]
    skills: BTreeMap<String, BTreeMap<String, Entry>>,
}

static LOCK: Mutex<()> = Mutex::new(());

pub fn record(skill: &str, model: &str, success: bool) {
    if skill.trim().is_empty() {
        return;
    }
    let _guard = LOCK.lock();
    let Ok(path) = path() else {
        return;
    };
    let _ = record_at(&path, skill, model, success);
}

fn record_at(path: &PathBuf, skill: &str, model: &str, success: bool) -> Result<()> {
    let mut stats = read(path).unwrap_or_default();
    let model = if model.trim().is_empty() {
        "unknown"
    } else {
        model.trim()
    };
    let entry = stats
        .skills
        .entry(skill.trim().to_string())
        .or_default()
        .entry(model.to_string())
        .or_default();
    entry.runs = entry.runs.saturating_add(1);
    if success {
        entry.successes = entry.successes.saturating_add(1);
    } else {
        entry.failures = entry.failures.saturating_add(1);
    }
    entry.last_run = now_epoch();
    // Bound the file; oldest skills roll off when it grows too large.
    while stats.skills.len() > 200 {
        let Some(first) = stats.skills.keys().next().cloned() else {
            break;
        };
        stats.skills.remove(&first);
    }
    write(path, &stats)
}

/// Human-readable health report. A skill is flaky when it has at least three
/// runs and a success rate below 50%.
pub fn report() -> String {
    let Ok(path) = path() else {
        return "Skill stats unavailable.".to_string();
    };
    report_at(&path)
}

fn report_at(path: &PathBuf) -> String {
    let stats = read(path).unwrap_or_default();
    if stats.skills.is_empty() {
        return "No skill runs recorded yet.".to_string();
    }
    let mut lines = vec![format!(
        "{:<20} {:<24} {:>6} {:>8} {:>10}  status",
        "skill", "model", "runs", "success", "success%"
    )];
    let mut flaky = Vec::new();
    for (skill, models) in &stats.skills {
        for (model, entry) in models {
            let percent = if entry.runs == 0 {
                0.0
            } else {
                entry.successes as f64 / entry.runs as f64 * 100.0
            };
            let status = if entry.runs >= 3 && percent < 50.0 {
                flaky.push(skill.clone());
                "flaky"
            } else {
                "ok"
            };
            lines.push(format!(
                "{skill:<20} {model:<24} {:>6} {:>8} {:>9.0}%  {status}",
                entry.runs, entry.successes, percent
            ));
        }
    }
    if !flaky.is_empty() {
        flaky.sort();
        flaky.dedup();
        lines.push(String::new());
        lines.push(format!("Flaky skills: {}", flaky.join(", ")));
    }
    lines.join("\n")
}

pub fn path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("PALICODE_SKILL_STATS") {
        return Ok(PathBuf::from(path));
    }
    let base = dirs::data_dir().context("cannot determine data directory")?;
    Ok(base.join(crate::config::APP_NAME).join("skill-stats.json"))
}

fn read(path: &PathBuf) -> Result<Stats> {
    let bytes = std::fs::read(path)?;
    serde_json::from_slice(&bytes).context("invalid skill stats JSON")
}

fn write(path: &PathBuf, stats: &Stats) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(stats)?;
    let temporary = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn records_and_flags_flaky_skills() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("stats.json");
        for _ in 0..4 {
            record_at(&path, "review", "local/qwen", false).unwrap();
        }
        let report = report_at(&path);
        assert!(report.contains("review"));
        assert!(report.contains("flaky"));
        assert!(report.contains("local/qwen"));
    }
}
