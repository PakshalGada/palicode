//! `palicode release` — version bump, changelog, commit, tag, and optional push.

use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Serialize)]
pub struct ReleasePlan {
    pub current: String,
    pub next: String,
    pub commits: usize,
    pub changelog: String,
    pub files: Vec<String>,
}

pub struct ReleaseOptions {
    pub bump: String,
    pub version: Option<String>,
    pub dry_run: bool,
    pub yes: bool,
    pub push: bool,
    pub changelog: bool,
    pub json: bool,
}

pub fn run(cwd: &Path, options: ReleaseOptions) -> Result<i32> {
    let (current, source) = current_version(cwd)?;
    let next = match &options.version {
        Some(version) => normalize(version)?,
        None => bump_version(&current, &options.bump)?,
    };
    let tag = last_tag(cwd).unwrap_or_default();
    let range = if tag.is_empty() {
        "HEAD".to_string()
    } else {
        format!("{tag}..HEAD")
    };
    let commits = commits(cwd, &range)?;
    let changelog = changelog_block(&next, &commits);
    let mut files = vec![source.clone()];
    if options.changelog && cwd.join("CHANGELOG.md").is_file() {
        files.push("CHANGELOG.md".to_string());
    }
    let plan = ReleasePlan {
        current: current.clone(),
        next: next.clone(),
        commits: commits.len(),
        changelog: changelog.clone(),
        files: files.clone(),
    };
    if options.dry_run || !options.yes {
        if options.json {
            println!("{}", serde_json::to_string_pretty(&plan)?);
        } else {
            println!("release plan: v{current} -> v{next}");
            println!(
                "{} commit(s) since {}",
                commits.len(),
                if tag.is_empty() { "the start" } else { &tag }
            );
            println!("\n{changelog}");
            println!("\nfiles: {}", files.join(", "));
            if !options.yes {
                println!("\nre-run with --yes to write, commit, and tag");
            }
        }
        return Ok(0);
    }
    set_version(cwd, &source, &next)?;
    if options.changelog && cwd.join("CHANGELOG.md").is_file() {
        prepend_changelog(cwd, &changelog)?;
    }
    let mut add = vec!["add"];
    add.extend(files.iter().map(String::as_str));
    git(cwd, &add)?;
    git(cwd, &["commit", "-m", &format!("release: v{next}")])?;
    git(cwd, &["tag", &format!("v{next}")])?;
    if options.push {
        git(cwd, &["push"])?;
        git(cwd, &["push", "--tags"])?;
    }
    if options.json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        println!(
            "released v{next}{}",
            if options.push { " (pushed)" } else { "" }
        );
    }
    Ok(0)
}

fn current_version(cwd: &Path) -> Result<(String, String)> {
    let cargo = cwd.join("Cargo.toml");
    if cargo.is_file() {
        let text = std::fs::read_to_string(&cargo)?;
        if let Some(version) = text.lines().find_map(|line| {
            line.trim()
                .strip_prefix("version = \"")
                .and_then(|line| line.strip_suffix('"'))
        }) {
            return Ok((version.to_string(), "Cargo.toml".to_string()));
        }
    }
    let package = cwd.join("package.json");
    if package.is_file() {
        let value: serde_json::Value = serde_json::from_slice(&std::fs::read(&package)?)?;
        if let Some(version) = value.get("version").and_then(|value| value.as_str()) {
            return Ok((version.to_string(), "package.json".to_string()));
        }
    }
    bail!("cannot find a version in Cargo.toml or package.json")
}

fn normalize(version: &str) -> Result<String> {
    let version = version.trim().trim_start_matches('v');
    if version.split('.').count() != 3
        || version.split('.').any(|part| part.parse::<u64>().is_err())
    {
        bail!("version must be semver (major.minor.patch), got '{version}'");
    }
    Ok(version.to_string())
}

fn bump_version(current: &str, bump: &str) -> Result<String> {
    let parts: Vec<u64> = current
        .trim()
        .trim_start_matches('v')
        .split('.')
        .map(|part| part.parse::<u64>())
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("cannot parse current version '{current}'"))?;
    if parts.len() != 3 {
        bail!("current version is not semver: {current}");
    }
    let (major, minor, patch) = (parts[0], parts[1], parts[2]);
    Ok(match bump.trim().to_ascii_lowercase().as_str() {
        "major" => format!("{}.0.0", major + 1),
        "minor" => format!("{major}.{}.0", minor + 1),
        "patch" => format!("{major}.{minor}.{}", patch + 1),
        "none" => current.trim_start_matches('v').to_string(),
        other => bail!("unknown bump '{other}' (major | minor | patch | none)"),
    })
}

fn last_tag(cwd: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["describe", "--tags", "--abbrev=0"])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn commits(cwd: &Path, range: &str) -> Result<Vec<String>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["log", range, "--format=%s"])
        .output()
        .context("cannot run git log")?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

fn changelog_block(version: &str, commits: &[String]) -> String {
    let mut groups: std::collections::BTreeMap<&str, Vec<String>> =
        std::collections::BTreeMap::new();
    for commit in commits {
        let (kind, text) = commit
            .split_once(':')
            .filter(|(prefix, _)| {
                prefix.len() < 12
                    && prefix
                        .chars()
                        .all(|ch| ch.is_ascii_lowercase() || ch == '(' || ch == ')')
            })
            .map(|(prefix, text)| {
                let prefix = prefix.split('(').next().unwrap_or(prefix);
                (prefix, text.trim().to_string())
            })
            .unwrap_or(("other", commit.clone()));
        let group = match kind {
            "feat" => "Added",
            "fix" => "Fixed",
            "perf" => "Performance",
            "docs" => "Docs",
            "refactor" | "test" | "chore" => "Internal",
            _ => "Other",
        };
        groups.entry(group).or_default().push(text);
    }
    let date = today();
    let mut lines = vec![format!("## v{version} — {date}")];
    if commits.is_empty() {
        lines.push("- No commits since the last release.".to_string());
    }
    for (group, entries) in groups {
        lines.push(format!("### {group}"));
        for entry in entries {
            lines.push(format!("- {entry}"));
        }
    }
    lines.join("\n")
}

pub fn today_public() -> String {
    today()
}

fn today() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    // Civil date from Unix days (UTC), avoiding a chrono dependency.
    let days = now / 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    format!("{year:04}-{month:02}-{day:02}")
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

fn set_version(cwd: &Path, source: &str, version: &str) -> Result<()> {
    let path = cwd.join(source);
    if source == "Cargo.toml" {
        let text = std::fs::read_to_string(&path)?;
        let mut replaced = false;
        let updated = text
            .lines()
            .map(|line| {
                if !replaced && line.trim_start().starts_with("version = \"") {
                    replaced = true;
                    format!("version = \"{version}\"")
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        crate::util::fsio::write_atomic(&path, updated.as_bytes())?;
    } else {
        let mut value: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "version".to_string(),
                serde_json::Value::String(version.to_string()),
            );
        }
        crate::util::fsio::write_atomic(&path, serde_json::to_vec_pretty(&value)?.as_slice())?;
    }
    Ok(())
}

fn prepend_changelog(cwd: &Path, block: &str) -> Result<()> {
    let path = cwd.join("CHANGELOG.md");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|_| "# Changelog\n\n".to_string());
    let updated = if let Some(index) = text.find("\n## ") {
        format!("{}\n\n{block}\n{}", &text[..index], &text[index..])
    } else {
        format!("{}\n\n{block}\n", text.trim_end())
    };
    crate::util::fsio::write_atomic(&path, updated.as_bytes())?;
    Ok(())
}

fn git(cwd: &Path, args: &[&str]) -> Result<()> {
    let status = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .status()
        .context("cannot run git")?;
    if !status.success() {
        bail!("git {} failed", args.join(" "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bumps_semver() {
        assert_eq!(bump_version("1.2.3", "patch").unwrap(), "1.2.4");
        assert_eq!(bump_version("1.2.3", "minor").unwrap(), "1.3.0");
        assert_eq!(bump_version("1.2.3", "major").unwrap(), "2.0.0");
        assert_eq!(bump_version("1.2.3", "none").unwrap(), "1.2.3");
        assert!(bump_version("1.2.3", "nope").is_err());
    }

    #[test]
    fn groups_conventional_commits() {
        let commits = vec![
            "feat: add search".to_string(),
            "fix(api): handle empty body".to_string(),
            "random change".to_string(),
        ];
        let block = changelog_block("1.0.0", &commits);
        assert!(block.contains("### Added"));
        assert!(block.contains("add search"));
        assert!(block.contains("### Fixed"));
        assert!(block.contains("handle empty body"));
        assert!(block.contains("### Other"));
    }

    #[test]
    fn converts_unix_days_to_civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_000), (2024, 10, 4));
    }
}
