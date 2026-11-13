//! Git inspection and safe mutation tools.

use super::{
    Tool, ToolContext, ToolOutput, optional_bool, optional_str, optional_u64, required_str,
    schema_object,
};
use crate::tools::process::{self, ProcessOutput};
use crate::util::text::truncate_middle;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::time::Duration;

pub struct GitStatus;
pub struct GitDiff;
pub struct GitLog;
pub struct GitShow;
pub struct GitBlame;
pub struct GitCommit;
pub struct GitBranch;
pub struct GitPr;

#[async_trait]
impl Tool for GitLog {
    fn name(&self) -> &'static str {
        "git_log"
    }

    fn description(&self) -> &'static str {
        "Show git commit history for the repository (or one path). Defaults to a one-line \
         summary per commit; pass stat=true to include per-file change counts."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "rev": {
                    "type": "string",
                    "description": "Revision or range, e.g. 'HEAD', 'main', 'HEAD~5..HEAD'. Default HEAD."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 200,
                    "description": "Maximum commits. Default 20."
                },
                "oneline": {
                    "type": "boolean",
                    "description": "One line per commit (--oneline). Default true."
                },
                "stat": {
                    "type": "boolean",
                    "description": "Include a diffstat per commit. Default false."
                },
                "path": {"type": "string", "description": "Limit history to this path."}
            }),
            &[],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let rev = optional_str(&args, "rev").unwrap_or("HEAD").to_string();
        let limit = optional_u64(&args, "limit")?.unwrap_or(20).clamp(1, 200);
        let oneline = optional_bool(&args, "oneline", true)?;
        let stat = optional_bool(&args, "stat", false)?;

        let mut git_args = vec!["log".to_string(), "--no-color".to_string()];
        if oneline {
            git_args.push("--oneline".to_string());
        }
        if stat {
            git_args.push("--stat".to_string());
        }
        git_args.push(format!("-{limit}"));
        git_args.push(rev);
        if let Some(path) = optional_str(&args, "path").filter(|path| !path.trim().is_empty()) {
            let resolved = ctx.resolve(path)?;
            git_args.push("--".to_string());
            git_args.push(resolved.display().to_string());
        }

        let output = run_git(&git_args, ctx).await?;
        ensure_success(&output, "git log")?;
        let mut text = output.stdout.trim_end().to_string();
        if text.is_empty() {
            text = "(no commits)".to_string();
        } else {
            text = truncate_middle(&text, ctx.max_output_bytes);
        }
        Ok(ToolOutput::text(text))
    }
}

#[async_trait]
impl Tool for GitShow {
    fn name(&self) -> &'static str {
        "git_show"
    }

    fn description(&self) -> &'static str {
        "Show one commit (or stash/tag): its message and diff. Use rev to pick the commit \
         (default HEAD) and path to limit the diff."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "rev": {"type": "string", "description": "Commit-ish to show. Default HEAD."},
                "stat": {"type": "boolean", "description": "Show a diffstat summary instead of the full diff. Default false."},
                "path": {"type": "string", "description": "Limit the diff to this path."}
            }),
            &[],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let rev = optional_str(&args, "rev").unwrap_or("HEAD").to_string();
        let stat = optional_bool(&args, "stat", false)?;

        let mut git_args = vec![
            "show".to_string(),
            "--no-color".to_string(),
            "--no-ext-diff".to_string(),
        ];
        if stat {
            git_args.push("--stat".to_string());
        } else {
            git_args.push("-U3".to_string());
        }
        git_args.push(rev);
        if let Some(path) = optional_str(&args, "path").filter(|path| !path.trim().is_empty()) {
            let resolved = ctx.resolve(path)?;
            git_args.push("--".to_string());
            git_args.push(resolved.display().to_string());
        }

        let output = run_git(&git_args, ctx).await?;
        ensure_success(&output, "git show")?;
        let mut text = output.stdout.trim_end().to_string();
        if text.is_empty() {
            text = "(empty commit)".to_string();
        } else {
            text = truncate_middle(&text, ctx.max_output_bytes);
        }
        Ok(ToolOutput::text(text))
    }
}

#[async_trait]
impl Tool for GitBlame {
    fn name(&self) -> &'static str {
        "git_blame"
    }

    fn description(&self) -> &'static str {
        "Annotate a file with the commit that last changed each line. Pass start_line/end_line \
         to blame a range."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "path": {"type": "string", "description": "File to blame."},
                "rev": {"type": "string", "description": "Blame against this revision. Default HEAD."},
                "start_line": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "First line of the range to blame."
                },
                "end_line": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Last line of the range to blame."
                }
            }),
            &["path"],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let path = ctx.resolve(required_str(&args, "path")?)?;
        let rev = optional_str(&args, "rev").unwrap_or("").to_string();
        let start = optional_u64(&args, "start_line")?.map(|value| value.clamp(1, u64::MAX - 1));
        let end = optional_u64(&args, "end_line")?.map(|value| value.max(1));

        let mut git_args = vec![
            "blame".to_string(),
            "--color-lines".to_string(),
            "--date=short".to_string(),
        ];
        if let Some(start) = start.map(|value| value as usize) {
            let end = end.map(|value| value as usize).unwrap_or(start).max(start);
            git_args.push(format!("-L{start},{end}"));
        }
        if !rev.is_empty() {
            git_args.push(rev);
        }
        git_args.push("--".to_string());
        git_args.push(path.display().to_string());

        let output = run_git(&git_args, ctx).await?;
        ensure_success(&output, "git blame")?;
        let mut text = output.stdout.trim_end().to_string();
        if text.is_empty() {
            text = "(no annotations)".to_string();
        } else {
            text = truncate_middle(&text, ctx.max_output_bytes);
        }
        Ok(ToolOutput::text(text))
    }
}

#[async_trait]
impl Tool for GitStatus {
    fn name(&self) -> &'static str {
        "git_status"
    }

    fn description(&self) -> &'static str {
        "Show git status in porcelain format, including the current branch."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "path": {
                    "type": "string",
                    "description": "Limit output to this path. Defaults to the whole repository."
                }
            }),
            &[],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let mut git_args = vec![
            "status".to_string(),
            "--porcelain=v1".to_string(),
            "--branch".to_string(),
        ];
        if let Some(path) = optional_str(&args, "path").filter(|path| !path.trim().is_empty()) {
            let resolved = ctx.resolve(path)?;
            git_args.push("--".to_string());
            git_args.push(resolved.display().to_string());
        }

        let output = run_git(&git_args, ctx).await?;
        ensure_success(&output, "git status")?;
        let mut text = output.stdout.trim_end().to_string();
        if text.is_empty() {
            text = "(clean working tree)".to_string();
        }
        if output.stdout_truncated {
            text.push_str("\n(status output truncated)");
        }
        Ok(ToolOutput::text(text))
    }
}

#[async_trait]
impl Tool for GitDiff {
    fn name(&self) -> &'static str {
        "git_diff"
    }

    fn description(&self) -> &'static str {
        "Show unstaged or staged git changes as a unified diff. Use stat=true for a summary."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "staged": {"type": "boolean", "description": "Show staged changes (--staged). Default false."},
                "stat": {"type": "boolean", "description": "Show a diffstat summary instead of the full diff. Default false."},
                "path": {"type": "string", "description": "Limit the diff to this path."},
                "context": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 20,
                    "description": "Lines of context. Default 3."
                }
            }),
            &[],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let staged = optional_bool(&args, "staged", false)?;
        let stat = optional_bool(&args, "stat", false)?;
        let context_lines = optional_u64(&args, "context")?.unwrap_or(3).min(20);

        let mut git_args = vec![
            "diff".to_string(),
            "--no-color".to_string(),
            "--no-ext-diff".to_string(),
        ];
        if staged {
            git_args.push("--staged".to_string());
        }
        if stat {
            git_args.push("--stat".to_string());
        } else {
            git_args.push(format!("-U{context_lines}"));
        }
        if let Some(path) = optional_str(&args, "path").filter(|path| !path.trim().is_empty()) {
            let resolved = ctx.resolve(path)?;
            git_args.push("--".to_string());
            git_args.push(resolved.display().to_string());
        }

        let output = run_git(&git_args, ctx).await?;
        ensure_success(&output, "git diff")?;

        let mut text = output.stdout.trim_end().to_string();
        if text.is_empty() {
            text = "(no changes)".to_string();
        } else {
            text = truncate_middle(&text, ctx.max_output_bytes);
        }
        if output.stdout_truncated {
            text.push_str("\n(diff truncated)");
        }
        Ok(ToolOutput::text(text))
    }
}

#[async_trait]
impl Tool for GitCommit {
    fn name(&self) -> &'static str {
        "git_commit"
    }

    fn description(&self) -> &'static str {
        "Stage files and create a git commit. Never force-pushes or amends. Pass specific \
         paths, or set all=true to stage every change. The message should explain why the \
         change was made."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "message": {
                    "type": "string",
                    "description": "Commit message (subject line plus optional body)."
                },
                "paths": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Paths to stage. Ignored when all=true."
                },
                "all": {
                    "type": "boolean",
                    "description": "Stage all tracked and untracked changes (git add -A). Default false."
                }
            }),
            &["message"],
        )
    }

    fn category(&self) -> super::ToolCategory {
        super::ToolCategory::Git
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let message = required_str(&args, "message")?.trim().to_string();
        if message.is_empty() {
            bail!("commit message must not be empty");
        }
        let all = optional_bool(&args, "all", false)?;
        let paths: Vec<String> = args
            .get("paths")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if !all && paths.is_empty() {
            bail!("pass at least one path or set all=true");
        }

        let mut add = vec!["add".to_string()];
        if all {
            add.push("-A".to_string());
        } else {
            add.push("--".to_string());
            for path in &paths {
                add.push(ctx.resolve(path)?.display().to_string());
            }
        }
        let staged = run_git(&add, ctx).await?;
        ensure_success(&staged, "git add")?;

        let output = run_git(&["commit".to_string(), "-m".to_string(), message], ctx).await?;
        ensure_success(&output, "git commit")?;
        let mut text = output.stdout.trim_end().to_string();
        if text.is_empty() {
            text = "commit created".to_string();
        }
        Ok(ToolOutput::text(text))
    }
}

#[async_trait]
impl Tool for GitBranch {
    fn name(&self) -> &'static str {
        "git_branch"
    }

    fn description(&self) -> &'static str {
        "Create a git branch, optionally switching to it. Never deletes or force-updates \
         branches."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "name": {"type": "string", "description": "New branch name."},
                "from": {"type": "string", "description": "Starting revision. Default HEAD."},
                "checkout": {
                    "type": "boolean",
                    "description": "Switch to the new branch. Default true."
                }
            }),
            &["name"],
        )
    }

    fn category(&self) -> super::ToolCategory {
        super::ToolCategory::Git
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let name = required_str(&args, "name")?.trim().to_string();
        if name.is_empty() {
            bail!("branch name must not be empty");
        }
        let checkout = optional_bool(&args, "checkout", true)?;
        let from = optional_str(&args, "from")
            .map(str::trim)
            .filter(|value| !value.is_empty());

        let mut command = if checkout {
            vec!["checkout".to_string(), "-b".to_string(), name.clone()]
        } else {
            vec!["branch".to_string(), name.clone()]
        };
        if let Some(from) = from {
            command.push(from.to_string());
        }
        let output = run_git(&command, ctx).await?;
        ensure_success(&output, "git branch")?;
        let text = if output.stdout.trim().is_empty() {
            format!("branch '{name}' created")
        } else {
            output.stdout.trim_end().to_string()
        };
        Ok(ToolOutput::text(text))
    }
}

#[async_trait]
impl Tool for GitPr {
    fn name(&self) -> &'static str {
        "git_pr"
    }

    fn description(&self) -> &'static str {
        "Create a GitHub pull request with the `gh` CLI. Requires an authenticated gh \
         installation and a pushed branch. Never force-pushes."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "title": {"type": "string", "description": "Pull request title."},
                "body": {"type": "string", "description": "Pull request body."},
                "base": {"type": "string", "description": "Base branch. Default: repository default."},
                "head": {"type": "string", "description": "Head branch. Default: current branch."},
                "draft": {"type": "boolean", "description": "Create a draft PR. Default false."}
            }),
            &["title", "body"],
        )
    }

    fn category(&self) -> super::ToolCategory {
        super::ToolCategory::Git
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        if !has_program("gh") {
            bail!("`gh` is not installed; install the GitHub CLI to create pull requests");
        }
        let title = required_str(&args, "title")?.trim().to_string();
        let body = required_str(&args, "body")?.to_string();
        if title.is_empty() {
            bail!("pull request title must not be empty");
        }
        let mut command = tokio::process::Command::new("gh");
        command
            .arg("pr")
            .arg("create")
            .arg("--title")
            .arg(title)
            .arg("--body")
            .arg(body)
            .current_dir(&ctx.cwd);
        if let Some(base) = optional_str(&args, "base")
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            command.arg("--base").arg(base);
        }
        if let Some(head) = optional_str(&args, "head")
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            command.arg("--head").arg(head);
        }
        if optional_bool(&args, "draft", false)? {
            command.arg("--draft");
        }
        let output = process::run(command, Duration::from_secs(120), ctx.max_output_bytes).await?;
        ensure_success(&output, "gh pr create")?;
        let url = output.stdout.trim();
        Ok(ToolOutput::text(if url.is_empty() {
            "pull request created".to_string()
        } else {
            url.to_string()
        }))
    }
}

fn has_program(program: &str) -> bool {
    std::process::Command::new(program)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

async fn run_git(args: &[String], ctx: &ToolContext) -> Result<ProcessOutput> {
    let mut command = tokio::process::Command::new("git");
    command.arg("--no-pager").arg("-C").arg(&ctx.cwd).args(args);
    process::run(command, Duration::from_secs(60), ctx.max_output_bytes)
        .await
        .context("cannot run git")
}

fn ensure_success(output: &ProcessOutput, what: &str) -> Result<()> {
    if output.timed_out {
        bail!("{what} timed out");
    }
    if !output.success() {
        let stderr = output.stderr.trim();
        let message = if stderr.is_empty() {
            format!("{what} failed with exit code {:?}", output.exit_code())
        } else {
            format!("{what} failed: {stderr}")
        };
        bail!("{message}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ToolsConfig;
    use serde_json::json;
    use std::path::Path;
    use tempfile::tempdir;

    fn context(root: &Path) -> ToolContext {
        ToolContext::from_config(root, &ToolsConfig::default()).unwrap()
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    #[tokio::test]
    async fn reports_status_and_diff() {
        if !process::command_exists("git") {
            return;
        }
        let dir = tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        git(dir.path(), &["add", "a.txt"]);
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();

        let ctx = context(dir.path());
        let status = GitStatus.execute(json!({}), &ctx).await.unwrap();
        assert!(status.content.contains("a.txt"));

        let diff = GitDiff.execute(json!({}), &ctx).await.unwrap();
        assert!(diff.content.contains("+two"));
    }

    #[tokio::test]
    async fn commits_and_creates_branches() {
        if !process::command_exists("git") {
            return;
        }
        let dir = tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.email", "test@example.com"]);
        git(dir.path(), &["config", "user.name", "Test"]);
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();

        let ctx = context(dir.path());
        let commit = GitCommit
            .execute(json!({"message": "initial commit", "all": true}), &ctx)
            .await
            .unwrap();
        assert!(commit.content.contains("initial commit") || commit.content.contains("1 file"));

        let branch = GitBranch
            .execute(json!({"name": "feature/test", "checkout": true}), &ctx)
            .await
            .unwrap();
        assert!(branch.content.contains("feature/test"));

        let status = GitStatus.execute(json!({}), &ctx).await.unwrap();
        assert!(status.content.contains("feature/test"));
    }

    #[tokio::test]
    async fn commit_requires_a_message_and_paths() {
        if !process::command_exists("git") {
            return;
        }
        let dir = tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        let ctx = context(dir.path());
        let err = GitCommit
            .execute(json!({"message": "", "all": true}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("message"));
        let err = GitCommit
            .execute(json!({"message": "x"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("path"));
    }

    #[tokio::test]
    async fn pull_request_tool_requires_gh_and_a_title() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        if !has_program("gh") {
            let err = GitPr
                .execute(json!({"title": "x", "body": "y"}), &ctx)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("gh"));
            return;
        }
        let err = GitPr
            .execute(json!({"title": " ", "body": "y"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("title"));
    }

    #[tokio::test]
    async fn errors_outside_a_repository() {
        if !process::command_exists("git") {
            return;
        }
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let err = GitStatus.execute(json!({}), &ctx).await.unwrap_err();
        assert!(err.to_string().to_lowercase().contains("git"));
    }

    #[tokio::test]
    async fn log_show_and_blame_history() {
        if !process::command_exists("git") {
            return;
        }
        let dir = tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.email", "test@example.com"]);
        git(dir.path(), &["config", "user.name", "Test"]);
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        git(dir.path(), &["add", "a.txt"]);
        git(dir.path(), &["commit", "-q", "-m", "first commit"]);
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        git(dir.path(), &["add", "a.txt"]);
        git(dir.path(), &["commit", "-q", "-m", "second commit"]);

        let ctx = context(dir.path());
        let log = GitLog.execute(json!({"limit": 5}), &ctx).await.unwrap();
        assert!(
            log.content.contains("second commit"),
            "got: {}",
            log.content
        );
        assert!(log.content.contains("first commit"));

        let show = GitShow.execute(json!({"rev": "HEAD"}), &ctx).await.unwrap();
        assert!(
            show.content.contains("second commit"),
            "got: {}",
            show.content
        );
        assert!(show.content.contains("+two"));

        let blame = GitBlame
            .execute(json!({"path": "a.txt"}), &ctx)
            .await
            .unwrap();
        assert!(blame.content.contains("two"), "got: {}", blame.content);

        let ranged = GitLog
            .execute(json!({"rev": "HEAD~1..HEAD"}), &ctx)
            .await
            .unwrap();
        assert!(
            ranged.content.contains("second commit"),
            "got: {}",
            ranged.content
        );
        assert!(
            !ranged.content.contains("first commit"),
            "got: {}",
            ranged.content
        );
    }
}
