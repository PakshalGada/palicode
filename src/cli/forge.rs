//! Product flows: review a diff, implement an issue, and fix CI failures.
//!
//! GitHub interactions use the `gh` CLI. The agent runs locally; nothing is
//! pushed or commented without an explicit `--yes` (or interactive yes).

use crate::agent::{AgentEvent, AgentSession};
use crate::config::{ApprovalMode, Config};
use crate::tools::ToolContext;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;

#[derive(Debug, Deserialize)]
struct Issue {
    number: u64,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    url: String,
}

#[derive(Debug, Deserialize)]
struct GitLabIssue {
    iid: u64,
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    web_url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Forge {
    GitHub,
    GitLab,
}

impl Forge {
    fn detect(reference: &str) -> Self {
        if reference.to_ascii_lowercase().contains("gitlab")
            || std::env::var_os("PALICODE_FORGE")
                .is_some_and(|value| value.to_string_lossy().eq_ignore_ascii_case("gitlab"))
        {
            Forge::GitLab
        } else {
            Forge::GitHub
        }
    }
}

pub struct ReviewOptions {
    pub pr: Option<String>,
    pub diff: Option<std::path::PathBuf>,
    pub comment: bool,
    pub yes: bool,
    pub json: bool,
}

pub struct IssueOptions {
    pub reference: String,
    pub yes: bool,
    pub dry_run: bool,
    pub no_pr: bool,
    pub branch: Option<String>,
    pub json: bool,
}

pub struct CiOptions {
    pub run: Option<String>,
    pub log: Option<std::path::PathBuf>,
    pub yes: bool,
    pub json: bool,
}

pub async fn review(
    mut config: Config,
    ctx: &ToolContext,
    provider: Option<&str>,
    model: Option<&str>,
    options: ReviewOptions,
) -> Result<i32> {
    let forge = options
        .pr
        .as_deref()
        .map(Forge::detect)
        .unwrap_or(Forge::GitHub);
    let diff = read_diff(options.diff.as_deref(), options.pr.as_deref(), forge)?;
    if diff.trim().is_empty() {
        bail!("no diff to review");
    }
    config.general.approval_mode = ApprovalMode::Plan;
    let mut session =
        crate::cli::session::build_session(&config, ctx, provider, model, None).await?;
    session.set_system_prompt(
        "You are a strict senior code reviewer. Review only the provided diff and relevant code. \
         Report concrete bugs, missing tests, security issues, and regressions with file:line. \
         Do not modify files. End with a short verdict.",
    );
    let prompt = format!(
        "Review this diff:\n\n```diff\n{}\n```",
        truncate(&diff, 80_000)
    );
    let mut text = String::new();
    let mut sink = |event: AgentEvent| {
        if let AgentEvent::TextDelta(delta) = event {
            print!("{delta}");
            let _ = std::io::stdout().flush();
            text.push_str(&delta);
        }
    };
    session.run_turn(&prompt, &mut sink).await?;
    println!();
    if options.comment {
        let Some(pr) = options.pr.as_deref() else {
            bail!("--comment requires --pr");
        };
        if !options.yes && !confirm(&format!("Post this review as a comment on {pr}?")) {
            println!("not posted");
            return Ok(0);
        }
        match forge {
            Forge::GitHub => {
                gh(&["pr", "comment", pr, "--body", text.trim()])?;
            }
            Forge::GitLab => {
                glab(&["mr", "note", pr, "--message", text.trim()])?;
            }
        }
        println!("posted review to {pr}");
    }
    if options.json {
        println!(
            "{}",
            serde_json::json!({"diff_bytes": diff.len(), "review": text})
        );
    }
    Ok(0)
}

pub async fn issue(
    mut config: Config,
    ctx: &ToolContext,
    provider: Option<&str>,
    model: Option<&str>,
    options: IssueOptions,
) -> Result<i32> {
    let forge = Forge::detect(&options.reference);
    let issue = fetch_issue(&options.reference, forge)?;
    let branch = options
        .branch
        .unwrap_or_else(|| format!("issue-{}-{}", issue.number, slug(&issue.title)));
    if options.dry_run {
        println!("#{} {}", issue.number, issue.title);
        println!("{}", issue.url);
        println!("branch: {branch}");
        println!("\n{}", issue.body);
        return Ok(0);
    }
    ensure_git_repo(ctx.cwd.as_path())?;
    if !git_status_clean(ctx.cwd.as_path())? {
        bail!("worktree is not clean; commit or stash changes before implementing an issue");
    }
    if !options.yes
        && !confirm(&format!(
            "Implement issue #{} on branch '{branch}'?",
            issue.number
        ))
    {
        println!("cancelled");
        return Ok(0);
    }
    git(ctx.cwd.as_path(), &["checkout", "-b", &branch])?;
    config.general.approval_mode = ApprovalMode::FullAuto;
    let mut session =
        crate::cli::session::build_session(&config, ctx, provider, model, None).await?;
    let prompt = format!(
        "Implement GitHub issue #{}: {}\n{}\n\nBody:\n{}\n\n\
         Work in the current repository. Read the relevant files first, make focused changes, \
         and run the project's verification command before finishing.",
        issue.number, issue.title, issue.url, issue.body
    );
    let mut sink = text_sink();
    if let Err(err) = session.run_turn(&prompt, &mut sink).await {
        eprintln!("\nagent failed: {err:#}");
        eprintln!("changes are left on branch '{branch}' for inspection");
        return Ok(1);
    }
    println!();
    if !verify(&session).await? {
        eprintln!("verification failed; changes are left on branch '{branch}'");
        return Ok(1);
    }
    if !options.yes
        && !confirm(&format!(
            "Commit, push, and open a PR for issue #{}?",
            issue.number
        ))
    {
        println!("changes are left on branch '{branch}'");
        return Ok(0);
    }
    git(ctx.cwd.as_path(), &["add", "-A"])?;
    git(
        ctx.cwd.as_path(),
        &[
            "commit",
            "-m",
            &format!("fix: {} (#{})", issue.title, issue.number),
        ],
    )?;
    git(ctx.cwd.as_path(), &["push", "-u", "origin", &branch])?;
    if options.no_pr {
        println!("pushed branch {branch}");
        return Ok(0);
    }
    let body = format!(
        "Implements #{}.\n\n{}\n\n## Test plan\n\n- [x] Project verification command passed\n- [ ] Review the diff",
        issue.number,
        session
            .messages()
            .iter()
            .rev()
            .find_map(|message| message.content.as_deref())
            .unwrap_or("")
    );
    let output = match forge {
        Forge::GitHub => gh(&[
            "pr",
            "create",
            "--title",
            &issue.title,
            "--body",
            &body,
            "--head",
            &branch,
        ])?,
        Forge::GitLab => glab(&[
            "mr",
            "create",
            "--title",
            &issue.title,
            "--description",
            &body,
            "--source-branch",
            &branch,
            "--yes",
        ])?,
    };
    println!("{}", output.trim());
    if options.json {
        println!(
            "{}",
            serde_json::json!({"issue": issue.number, "branch": branch, "pr": output.trim()})
        );
    }
    Ok(0)
}

pub async fn ci_fix(
    mut config: Config,
    ctx: &ToolContext,
    provider: Option<&str>,
    model: Option<&str>,
    options: CiOptions,
) -> Result<i32> {
    let log = match (&options.run, &options.log) {
        (Some(run), _) => gh(&["run", "view", run, "--log-failed"])?,
        (None, Some(path)) => std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?,
        (None, None) => {
            let mut buffer = String::new();
            std::io::stdin().read_to_string(&mut buffer)?;
            buffer
        }
    };
    if log.trim().is_empty() {
        bail!("no CI log provided (use --run, --log, or stdin)");
    }
    if !options.yes && !confirm("Let the agent fix this CI failure in the current worktree?") {
        println!("cancelled");
        return Ok(0);
    }
    config.general.approval_mode = ApprovalMode::FullAuto;
    let mut session =
        crate::cli::session::build_session(&config, ctx, provider, model, None).await?;
    let prompt = format!(
        "A CI job failed. Reproduce the failing command locally, fix the root cause, and verify. \
         Do not disable checks.\n\n```log\n{}\n```",
        truncate(&log, 40_000)
    );
    let mut sink = text_sink();
    if let Err(err) = session.run_turn(&prompt, &mut sink).await {
        eprintln!("\nagent failed: {err:#}");
        return Ok(1);
    }
    println!();
    let passed = verify(&session).await?;
    if options.json {
        println!("{}", serde_json::json!({"verified": passed}));
    }
    Ok(if passed { 0 } else { 1 })
}

fn text_sink() -> impl FnMut(AgentEvent) {
    |event: AgentEvent| {
        if let AgentEvent::TextDelta(delta) = event {
            print!("{delta}");
            let _ = std::io::stdout().flush();
        }
    }
}

async fn verify(session: &AgentSession) -> Result<bool> {
    let Some(result) = session.run_verify().await else {
        return Ok(true);
    };
    let outcome = result?;
    if outcome.success {
        println!("verification passed: {}", outcome.command);
    } else {
        eprintln!(
            "verification failed: {}\n{}",
            outcome.command, outcome.detail
        );
    }
    Ok(outcome.success)
}

fn read_diff(path: Option<&Path>, pr: Option<&str>, forge: Forge) -> Result<String> {
    if let Some(pr) = pr {
        return match forge {
            Forge::GitHub => gh(&["pr", "diff", pr]),
            Forge::GitLab => glab(&["mr", "diff", pr]),
        };
    }
    if let Some(path) = path {
        return std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()));
    }
    let mut buffer = String::new();
    std::io::stdin().read_to_string(&mut buffer)?;
    Ok(buffer)
}

fn fetch_issue(reference: &str, forge: Forge) -> Result<Issue> {
    match forge {
        Forge::GitHub => {
            if !has_gh() {
                bail!(
                    "the `gh` CLI is required for GitHub issue flows; install it and run `gh auth login`"
                );
            }
            let output = gh(&[
                "issue",
                "view",
                reference,
                "--json",
                "number,title,body,url",
            ])?;
            serde_json::from_str(&output).context("invalid issue JSON from gh")
        }
        Forge::GitLab => {
            if !has_glab() {
                bail!(
                    "the `glab` CLI is required for GitLab issue flows; install it and run `glab auth login`"
                );
            }
            let output = glab(&["issue", "view", reference, "--output", "json"])?;
            let issue: GitLabIssue =
                serde_json::from_str(&output).context("invalid issue JSON from glab")?;
            Ok(Issue {
                number: issue.iid,
                title: issue.title,
                body: issue.description,
                url: issue.web_url,
            })
        }
    }
}

fn ensure_git_repo(cwd: &Path) -> Result<()> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .context("cannot run git")?;
    if !output.status.success() {
        bail!("not a git repository");
    }
    Ok(())
}

fn git_status_clean(cwd: &Path) -> Result<bool> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["status", "--porcelain"])
        .output()
        .context("cannot run git status")?;
    Ok(output.status.success() && output.stdout.iter().all(|byte| byte.is_ascii_whitespace()))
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

fn has_glab() -> bool {
    Command::new("glab")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn glab(args: &[&str]) -> Result<String> {
    let output = Command::new("glab")
        .args(args)
        .output()
        .context("cannot run glab; install GitLab CLI and run `glab auth login`")?;
    if !output.status.success() {
        bail!(
            "glab {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn has_gh() -> bool {
    Command::new("gh")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn gh(args: &[&str]) -> Result<String> {
    let output = Command::new("gh")
        .args(args)
        .output()
        .context("cannot run gh; install GitHub CLI and run `gh auth login`")?;
    if !output.status.success() {
        bail!(
            "gh {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn confirm(prompt: &str) -> bool {
    print!("{prompt} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn slug(value: &str) -> String {
    let mut slug = String::new();
    let mut hyphen = false;
    for ch in value.to_ascii_lowercase().chars() {
        if ch.is_alphanumeric() {
            slug.push(ch);
            hyphen = false;
        } else if !hyphen {
            slug.push('-');
            hyphen = true;
        }
    }
    slug.trim_matches('-').chars().take(60).collect()
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(limit).collect();
    truncated.push_str("\n… (truncated)");
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn review_reads_a_diff_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("change.diff");
        std::fs::write(&path, "--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old\n+new\n").unwrap();
        let diff = read_diff(Some(&path), None, Forge::GitHub).unwrap();
        assert!(diff.contains("+new"));
    }

    #[test]
    fn detects_forge_from_urls() {
        assert_eq!(
            Forge::detect("https://gitlab.com/g/p/-/issues/1"),
            Forge::GitLab
        );
        assert_eq!(
            Forge::detect("https://github.com/o/r/issues/1"),
            Forge::GitHub
        );
    }

    #[test]
    fn slugs_are_branch_safe() {
        assert_eq!(slug("Fix: Login/timeout!"), "fix-login-timeout");
    }

    #[test]
    fn detects_clean_git_state() {
        let dir = tempdir().unwrap();
        let _ = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["init", "-q"])
            .status();
        assert!(git_status_clean(dir.path()).unwrap());
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        assert!(!git_status_clean(dir.path()).unwrap());
    }
}
