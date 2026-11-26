//! `palicode skill` — list, lint, test, install, and inspect skills.

use crate::config::Config;
use crate::skills::{Skill, SkillRegistry, starters, telemetry};
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Subcommand)]
pub enum SkillAction {
    /// List loaded skills
    List,
    /// Validate skill schemas
    Lint {
        #[arg(long)]
        json: bool,
    },
    /// Run a skill's tests
    Test {
        /// Skill name (omit with --all)
        name: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Install a starter, local directory, or git URL
    Install {
        source: String,
        #[arg(long)]
        user: bool,
        #[arg(long)]
        force: bool,
    },
    /// Remove an installed skill
    Remove {
        name: String,
        #[arg(long)]
        user: bool,
    },
    /// Show local skill success/failure stats
    Health,
    /// Manage the built-in starter pack
    Pack {
        #[command(subcommand)]
        action: PackAction,
    },
}

#[derive(Debug, Subcommand)]
pub enum PackAction {
    /// List starter skills
    List,
    /// Install every starter skill
    Install {
        #[arg(long)]
        user: bool,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Serialize)]
struct LintReport {
    skills: usize,
    warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
struct TestReport {
    skill: String,
    test: String,
    passed: bool,
    expected_exit: i32,
    actual_exit: Option<i32>,
    detail: Option<String>,
}

pub async fn run(action: SkillAction, config: &Config, cwd: &Path) -> Result<i32> {
    match action {
        SkillAction::List => list(config, cwd),
        SkillAction::Lint { json } => lint(config, cwd, json),
        SkillAction::Test { name, all, json } => test(config, cwd, name, all, json).await,
        SkillAction::Install {
            source,
            user,
            force,
        } => install(cwd, &source, user, force),
        SkillAction::Remove { name, user } => remove(cwd, &name, user),
        SkillAction::Health => {
            println!("{}", telemetry::report());
            Ok(0)
        }
        SkillAction::Pack { action } => match action {
            PackAction::List => {
                for starter in starters::STARTERS {
                    println!("{:<20} {}", starter.name, first_line(starter.skill));
                }
                Ok(0)
            }
            PackAction::Install { user, force } => {
                let base = install_base(cwd, user)?;
                std::fs::create_dir_all(&base)?;
                let mut installed = 0;
                for starter in starters::STARTERS {
                    let target = base.join(starter.name);
                    if target.exists() && !force {
                        eprintln!("skip {} (exists; use --force)", starter.name);
                        continue;
                    }
                    if target.exists() {
                        std::fs::remove_dir_all(&target)?;
                    }
                    starters::install(&base, starter)?;
                    installed += 1;
                }
                println!(
                    "installed {installed} starter skill(s) in {}",
                    base.display()
                );
                Ok(0)
            }
        },
    }
}

fn list(config: &Config, cwd: &Path) -> Result<i32> {
    let registry = SkillRegistry::load(cwd, config.project_trusted);
    if registry.list().next().is_none() {
        println!("No skills loaded.");
    }
    for skill in registry.list() {
        let tests = skill.tests.len();
        let inputs = skill.inputs.len();
        println!(
            "{:<20} v{} {:<7} tests={} inputs={} {}",
            skill.name,
            skill.version,
            match skill.context {
                crate::skills::SkillContext::Inline => "inline",
                crate::skills::SkillContext::Fork => "fork",
            },
            tests,
            inputs,
            skill.description
        );
    }
    for warning in &registry.warnings {
        eprintln!("warning: {warning}");
    }
    Ok(0)
}

fn lint(config: &Config, cwd: &Path, json: bool) -> Result<i32> {
    let registry = SkillRegistry::load(cwd, config.project_trusted);
    let mut warnings = registry.warnings.clone();
    for skill in registry.list() {
        for error in skill.validate() {
            warnings.push(format!("{}: {error}", skill.name));
        }
    }
    let report = LintReport {
        skills: registry.list().count(),
        warnings: warnings.clone(),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if warnings.is_empty() {
        println!("{} skill(s) valid", report.skills);
    } else {
        for warning in &warnings {
            println!("error: {warning}");
        }
    }
    Ok(if warnings.is_empty() { 0 } else { 1 })
}

async fn test(
    config: &Config,
    cwd: &Path,
    name: Option<String>,
    all: bool,
    json: bool,
) -> Result<i32> {
    let registry = SkillRegistry::load(cwd, config.project_trusted);
    let skills: Vec<Skill> = if all {
        registry.list().cloned().collect()
    } else {
        let name = name.context("skill name is required (or use --all)")?;
        vec![
            registry
                .get(&name)
                .cloned()
                .with_context(|| format!("unknown skill '{name}'"))?,
        ]
    };
    if skills.is_empty() {
        bail!("no skills to test");
    }
    let mut reports = Vec::new();
    let mut failed = 0;
    for skill in skills {
        if skill.tests.is_empty() {
            if !json {
                println!("SKIP {} (no tests)", skill.name);
            }
            continue;
        }
        for test in &skill.tests {
            let dir = match &test.fixture {
                Some(fixture) => skill.dir.join(fixture),
                None => skill.dir.clone(),
            };
            let result = run_test_command(&dir, &test.command).await;
            let (actual, detail) = match result {
                Ok((code, output)) => (code, output),
                Err(err) => (None, format!("{err:#}")),
            };
            let passed = actual == Some(test.expected_exit);
            if !passed {
                failed += 1;
            }
            if !json {
                println!(
                    "{} {}::{} (exit {:?}, expected {})",
                    if passed { "PASS" } else { "FAIL" },
                    skill.name,
                    test.name,
                    actual,
                    test.expected_exit
                );
                if !passed && !detail.trim().is_empty() {
                    println!("  {}", crate::util::text::one_line(&detail, 300));
                }
            }
            reports.push(TestReport {
                skill: skill.name.clone(),
                test: test.name.clone(),
                passed,
                expected_exit: test.expected_exit,
                actual_exit: actual,
                detail: (!passed).then_some(detail),
            });
        }
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    }
    println!("{} test(s) run, {} failed", reports.len(), failed);
    Ok(if failed == 0 { 0 } else { 1 })
}

async fn run_test_command(dir: &Path, command: &str) -> Result<(Option<i32>, String)> {
    let mut builder = if cfg!(windows) {
        let mut builder = tokio::process::Command::new("powershell");
        builder.args(["-NoProfile", "-Command", command]);
        builder
    } else {
        let mut builder = tokio::process::Command::new("/bin/sh");
        builder.args(["-c", command]);
        builder
    };
    builder.current_dir(dir).env("NO_COLOR", "1");
    let output = tokio::time::timeout(Duration::from_secs(60), builder.output())
        .await
        .context("skill test timed out")??;
    let mut detail = String::new();
    if !output.stdout.is_empty() {
        detail.push_str(&String::from_utf8_lossy(&output.stdout));
    }
    if !output.stderr.is_empty() {
        if !detail.is_empty() {
            detail.push('\n');
        }
        detail.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    Ok((output.status.code(), detail))
}

fn install(cwd: &Path, source: &str, user: bool, force: bool) -> Result<i32> {
    let base = install_base(cwd, user)?;
    std::fs::create_dir_all(&base)?;
    let (name, source_dir, temp) = if let Some(starter) = starters::find(source) {
        let temp = TempDir::create()?;
        let dir = temp.path().join(starter.name);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("SKILL.md"), starter.skill)?;
        std::fs::write(dir.join("tests.toml"), starter.tests)?;
        (starter.name.to_string(), dir, Some(temp))
    } else if Path::new(source).is_dir() {
        let dir = PathBuf::from(source);
        let name = dir
            .file_name()
            .and_then(|name| name.to_str())
            .context("source directory has no name")?
            .to_string();
        (name, dir, None)
    } else if source.starts_with("http") || source.starts_with("git@") || source.ends_with(".git") {
        let temp = TempDir::create()?;
        let status = std::process::Command::new("git")
            .args(["clone", "--depth", "1", source])
            .arg(temp.path())
            .status()
            .context("cannot run git clone")?;
        if !status.success() {
            bail!("git clone failed for {source}");
        }
        let dir = locate_skill_dir(temp.path())?;
        let name = dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("skill")
            .to_string();
        (name, dir, Some(temp))
    } else {
        bail!("unknown skill source '{source}' (starter name, local directory, or git URL)");
    };
    if !source_dir.join("SKILL.md").is_file() {
        bail!("{} does not contain SKILL.md", source_dir.display());
    }
    let target = base.join(&name);
    if target.exists() {
        if !force {
            bail!("skill '{name}' already exists (use --force to replace)");
        }
        std::fs::remove_dir_all(&target)?;
    }
    copy_dir(&source_dir, &target)?;
    let checksum = sha256_file(&target.join("SKILL.md"))?;
    let version = read_version(&target.join("SKILL.md"));
    record_manifest(cwd, user, &name, &version, &checksum, source)?;
    println!(
        "installed {name} v{version} ({checksum}) in {}",
        target.display()
    );
    drop(temp);
    Ok(0)
}

fn remove(cwd: &Path, name: &str, user: bool) -> Result<i32> {
    let base = install_base(cwd, user)?;
    let target = base.join(name);
    if !target.exists() {
        bail!("skill '{name}' is not installed in {}", base.display());
    }
    std::fs::remove_dir_all(&target)?;
    remove_manifest(cwd, user, name)?;
    println!("removed {name}");
    Ok(0)
}

fn install_base(cwd: &Path, user: bool) -> Result<PathBuf> {
    if user {
        crate::skills::user_skills_dir().context("cannot determine user skills directory")
    } else {
        Ok(cwd.join(".palicode").join("skills"))
    }
}

fn locate_skill_dir(root: &Path) -> Result<PathBuf> {
    if root.join("SKILL.md").is_file() {
        return Ok(root.to_path_buf());
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if dir.join("SKILL.md").is_file() {
            return Ok(dir);
        }
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) && entry.file_name() != ".git"
                {
                    stack.push(entry.path());
                }
            }
        }
    }
    bail!("no SKILL.md found in the cloned repository")
}

fn copy_dir(source: &Path, destination: &Path) -> Result<()> {
    std::fs::create_dir_all(destination)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path)?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn read_version(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("version:")
                .map(|value| value.trim().trim_matches('"').to_string())
        })
        .unwrap_or_else(|| "1".to_string())
}

fn manifest_path(cwd: &Path, user: bool) -> PathBuf {
    if user {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(crate::config::APP_NAME)
            .join("skills.lock.json")
    } else {
        cwd.join(".palicode").join("skills.lock.json")
    }
}

fn record_manifest(
    cwd: &Path,
    user: bool,
    name: &str,
    version: &str,
    checksum: &str,
    source: &str,
) -> Result<()> {
    let path = manifest_path(cwd, user);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut entries: Vec<serde_json::Value> = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    entries.retain(|entry| entry.get("name").and_then(|name| name.as_str()) != Some(name));
    entries.push(serde_json::json!({
        "name": name,
        "version": version,
        "checksum": checksum,
        "source": source,
    }));
    crate::util::fsio::write_atomic(&path, serde_json::to_vec_pretty(&entries)?.as_slice())?;
    Ok(())
}

fn remove_manifest(cwd: &Path, user: bool, name: &str) -> Result<()> {
    let path = manifest_path(cwd, user);
    let Ok(bytes) = std::fs::read(&path) else {
        return Ok(());
    };
    let mut entries: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap_or_default();
    entries.retain(|entry| entry.get("name").and_then(|name| name.as_str()) != Some(name));
    crate::util::fsio::write_atomic(&path, serde_json::to_vec_pretty(&entries)?.as_slice())?;
    Ok(())
}

fn first_line(skill: &str) -> String {
    skill
        .lines()
        .find_map(|line| line.strip_prefix("description: "))
        .unwrap_or("")
        .to_string()
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn create() -> Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "palicode-skill-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
