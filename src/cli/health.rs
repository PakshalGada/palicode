//! `palicode health` — repo health score and actionable fixes.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckResult {
    pub name: String,
    pub status: String,
    pub weight: u32,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HealthEntry {
    at: u64,
    score: u32,
    checks: Vec<CheckResult>,
}

pub async fn run(cwd: &Path, json: bool, quick: bool, save: bool) -> Result<i32> {
    let mut checks = Vec::new();
    let mut fixes = Vec::new();
    if cwd.join("Cargo.toml").is_file() {
        checks.push(
            command_check(
                "cargo fmt",
                10,
                cwd,
                "cargo",
                &["fmt", "--all", "--", "--check"],
            )
            .await,
        );
        checks.push(
            command_check(
                "cargo clippy",
                15,
                cwd,
                "cargo",
                &["clippy", "--all-targets", "--", "-D", "warnings"],
            )
            .await,
        );
        if !quick {
            checks.push(command_check("cargo test", 25, cwd, "cargo", &["test", "--quiet"]).await);
        }
        if command_exists("cargo-audit").await {
            checks
                .push(command_check("cargo audit", 10, cwd, "cargo", &["audit", "--quiet"]).await);
        }
    }
    if cwd.join("package.json").is_file()
        && let Ok(text) = std::fs::read_to_string(cwd.join("package.json"))
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(scripts) = value.get("scripts").and_then(|value| value.as_object())
    {
        if scripts.contains_key("lint") {
            checks.push(
                command_check(
                    "npm run lint",
                    15,
                    cwd,
                    "npm",
                    &["run", "lint", "--if-present"],
                )
                .await,
            );
        }
        if !quick && scripts.contains_key("test") {
            checks.push(command_check("npm test", 25, cwd, "npm", &["test", "--if-present"]).await);
        }
        if scripts.contains_key("build") {
            checks.push(
                command_check(
                    "npm build",
                    15,
                    cwd,
                    "npm",
                    &["run", "build", "--if-present"],
                )
                .await,
            );
        }
    }
    if cwd.join("pyproject.toml").is_file()
        || cwd.join("requirements.txt").is_file()
        || cwd.join("setup.py").is_file()
    {
        if command_exists("pytest").await {
            checks.push(command_check("pytest", 25, cwd, "python3", &["-m", "pytest", "-q"]).await);
        } else if !quick {
            checks.push(
                command_check("unittest", 20, cwd, "python3", &["-m", "unittest", "-q"]).await,
            );
        }
        if command_exists("ruff").await {
            checks.push(command_check("ruff", 10, cwd, "ruff", &["check", "."]).await);
        }
    }
    if cwd.join("go.mod").is_file() {
        checks.push(gofmt_check(cwd).await);
        checks.push(command_check("go vet", 15, cwd, "go", &["vet", "./..."]).await);
        if !quick {
            checks.push(command_check("go test", 25, cwd, "go", &["test", "./..."]).await);
        }
    }
    checks.push(docs_check(cwd, "README.md", 5));
    checks.push(docs_check(cwd, "LICENSE", 5));
    checks.push(docs_check(cwd, "CHANGELOG.md", 5));
    checks.push(ci_check(cwd));

    let total: u32 = checks
        .iter()
        .filter(|check| check.status != "skip")
        .map(|check| check.weight)
        .sum();
    let passed: u32 = checks
        .iter()
        .filter(|check| check.status == "pass")
        .map(|check| check.weight)
        .sum();
    let score = passed.saturating_mul(100).checked_div(total).unwrap_or(0);
    for check in &checks {
        if check.status == "fail" {
            fixes.push(fix_for(&check.name));
        }
    }
    if save {
        append_history(cwd, score, &checks)?;
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "score": score,
                "checks": checks,
                "fixes": fixes,
            }))?
        );
    } else {
        println!("repo health: {score}/100\n");
        for check in &checks {
            let detail = check
                .detail
                .as_deref()
                .map(|detail| format!(" — {}", crate::util::text::one_line(detail, 100)))
                .unwrap_or_default();
            println!(
                "{:<16} {:<5}{detail}",
                check.name,
                check.status.to_uppercase()
            );
        }
        if !fixes.is_empty() {
            println!("\nfixes:");
            for fix in fixes {
                println!("- {fix}");
            }
        }
        if save {
            println!("\nhistory: {}", history_path(cwd).display());
        }
    }
    Ok(0)
}

async fn command_check(
    name: &str,
    weight: u32,
    cwd: &Path,
    program: &str,
    args: &[&str],
) -> CheckResult {
    let result = tokio::time::timeout(
        Duration::from_secs(300),
        tokio::process::Command::new(program)
            .args(args)
            .current_dir(cwd)
            .env("NO_COLOR", "1")
            .output(),
    )
    .await;
    match result {
        Ok(Ok(output)) if output.status.success() => CheckResult {
            name: name.to_string(),
            status: "pass".to_string(),
            weight,
            detail: None,
        },
        Ok(Ok(output)) => CheckResult {
            name: name.to_string(),
            status: "fail".to_string(),
            weight,
            detail: Some(format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )),
        },
        Ok(Err(err)) => CheckResult {
            name: name.to_string(),
            status: "skip".to_string(),
            weight,
            detail: Some(err.to_string()),
        },
        Err(_) => CheckResult {
            name: name.to_string(),
            status: "fail".to_string(),
            weight,
            detail: Some("timed out".to_string()),
        },
    }
}

async fn command_exists(program: &str) -> bool {
    tokio::process::Command::new(program)
        .arg("--version")
        .output()
        .await
        .map(|output| output.status.success())
        .unwrap_or(false)
}

async fn gofmt_check(cwd: &Path) -> CheckResult {
    let result = tokio::process::Command::new("gofmt")
        .args(["-l", "."])
        .current_dir(cwd)
        .output()
        .await;
    match result {
        Ok(output) if output.status.success() && output.stdout.is_empty() => CheckResult {
            name: "gofmt".to_string(),
            status: "pass".to_string(),
            weight: 10,
            detail: None,
        },
        Ok(output) => CheckResult {
            name: "gofmt".to_string(),
            status: "fail".to_string(),
            weight: 10,
            detail: Some(String::from_utf8_lossy(&output.stdout).to_string()),
        },
        Err(err) => CheckResult {
            name: "gofmt".to_string(),
            status: "skip".to_string(),
            weight: 10,
            detail: Some(err.to_string()),
        },
    }
}

fn docs_check(cwd: &Path, file: &str, weight: u32) -> CheckResult {
    CheckResult {
        name: file.to_string(),
        status: if cwd.join(file).is_file() {
            "pass"
        } else {
            "fail"
        }
        .to_string(),
        weight,
        detail: None,
    }
}

fn ci_check(cwd: &Path) -> CheckResult {
    let found = cwd.join(".github").join("workflows").is_dir()
        || cwd.join(".gitlab-ci.yml").is_file()
        || cwd.join("Jenkinsfile").is_file();
    CheckResult {
        name: "ci config".to_string(),
        status: if found { "pass" } else { "fail" }.to_string(),
        weight: 10,
        detail: None,
    }
}

fn fix_for(check: &str) -> String {
    match check {
        "cargo fmt" => "run `cargo fmt --all`".to_string(),
        "cargo clippy" => {
            "fix clippy warnings (`cargo clippy --all-targets -- -D warnings`)".to_string()
        }
        "cargo test" => "make the failing tests pass".to_string(),
        "cargo audit" => "upgrade vulnerable dependencies".to_string(),
        "npm run lint" => "run the project linter and fix the reported issues".to_string(),
        "npm test" => "make the failing JavaScript tests pass".to_string(),
        "npm build" => "make the production build pass".to_string(),
        "pytest" | "unittest" => "make the failing Python tests pass".to_string(),
        "ruff" => "run `ruff check --fix .` and review the remainder".to_string(),
        "gofmt" => "run `gofmt -w .`".to_string(),
        "go vet" => "fix `go vet` findings".to_string(),
        "go test" => "make the failing Go tests pass".to_string(),
        "README.md" => "add a README with setup, build, and test instructions".to_string(),
        "LICENSE" => "add a LICENSE file".to_string(),
        "CHANGELOG.md" => "start a CHANGELOG.md".to_string(),
        "ci config" => "add a CI workflow under .github/workflows".to_string(),
        other => format!("address the {other} check"),
    }
}

fn history_path(cwd: &Path) -> PathBuf {
    cwd.join(".palicode").join("cache").join("health.json")
}

fn append_history(cwd: &Path, score: u32, checks: &[CheckResult]) -> Result<()> {
    let path = history_path(cwd);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut entries: Vec<HealthEntry> = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    entries.push(HealthEntry {
        at: crate::state::now_epoch() as u64,
        score,
        checks: checks.to_vec(),
    });
    if entries.len() > 50 {
        entries.remove(0);
    }
    crate::util::fsio::write_atomic(&path, serde_json::to_vec_pretty(&entries)?.as_slice())
        .context("cannot write health history")?;
    Ok(())
}

#[allow(dead_code)]
fn trend(entries: &[HealthEntry]) -> Option<i32> {
    if entries.len() < 2 {
        return None;
    }
    Some(entries[entries.len() - 1].score as i32 - entries[entries.len() - 2].score as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn writes_history_and_trend() {
        let dir = tempdir().unwrap();
        append_history(dir.path(), 70, &[]).unwrap();
        append_history(dir.path(), 80, &[]).unwrap();
        let entries: Vec<HealthEntry> =
            serde_json::from_slice(&std::fs::read(history_path(dir.path())).unwrap()).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(trend(&entries), Some(10));
    }

    #[test]
    fn fix_list_is_actionable() {
        assert!(fix_for("cargo fmt").contains("cargo fmt"));
        assert!(fix_for("unknown").contains("unknown"));
    }
}
