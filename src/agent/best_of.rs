//! Best-of-N candidate generation with diff-only selection.
//!
//! Candidates run in isolated temporary copies of the workspace. Only the
//! selected candidate's changed files are written back; if verification fails,
//! the original files are restored and the next candidate is tried.

use crate::agent::profile;
use crate::agent::{AgentSession, VerifyOutcome};
use crate::config::{ApprovalMode, Config, ModelProfile};
use crate::provider::Provider;
use crate::tools::ToolContext;
use anyhow::{Context, Result};
use ignore::WalkBuilder;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, warn};

const MAX_CANDIDATES: usize = 5;
const MAX_WORKSPACE_FILES: usize = 5_000;
const CANDIDATE_TIMEOUT_SECS: u64 = 600;

#[derive(Debug, Clone, Copy)]
pub struct BestOfOptions {
    pub candidates: usize,
    pub budget_tokens: u64,
    pub max_budget_usd: Option<f64>,
}

#[derive(Debug)]
pub struct BestOfOutcome {
    pub applied: bool,
    pub files: Vec<String>,
    pub text: String,
    pub verify: Option<VerifyOutcome>,
    pub reports: Vec<CandidateReport>,
}

#[derive(Debug)]
pub struct CandidateReport {
    pub index: usize,
    pub files: Vec<String>,
    pub score: i32,
    pub tokens: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
struct FileChange {
    path: String,
    old: Option<String>,
    new: Option<String>,
}

#[derive(Debug)]
struct Candidate {
    index: usize,
    text: String,
    changes: Vec<FileChange>,
    tokens: u64,
    error: Option<String>,
    score: i32,
}

/// How many candidates a profile should use.
pub fn effective_candidates(config: &Config, profile: ModelProfile) -> usize {
    let configured = config.general.best_of_n;
    if configured > 0 {
        configured.min(MAX_CANDIDATES)
    } else if profile == ModelProfile::Local {
        3
    } else {
        1
    }
}

pub async fn run(
    config: &Config,
    provider: Arc<dyn Provider>,
    model: &str,
    ctx: &ToolContext,
    prompt: &str,
    options: BestOfOptions,
) -> Result<BestOfOutcome> {
    let count = options.candidates.clamp(1, MAX_CANDIDATES);
    let base = ctx.cwd.clone();
    if workspace_size(&base)? > MAX_WORKSPACE_FILES {
        anyhow::bail!("best-of-N skipped: workspace has more than {MAX_WORKSPACE_FILES} files");
    }
    let mut candidates = Vec::new();
    let mut spent = 0u64;
    for index in 0..count {
        let temp = TempDir::create()?;
        let copy_count = copy_workspace(&base, temp.path())?;
        debug!(
            candidate = index + 1,
            files = copy_count,
            "best-of candidate copy"
        );
        let mut candidate_config = config.clone();
        candidate_config.general.approval_mode = ApprovalMode::FullAuto;
        candidate_config.general.verify_command = None;
        candidate_config.general.handoff_on_exit = false;
        candidate_config.general.best_of_n = 1;
        let candidate_ctx = match ToolContext::from_config_full(
            temp.path(),
            &candidate_config.tools,
            &candidate_config.web,
            &candidate_config.lsp,
            &candidate_config.sandbox,
            &candidate_config.mcp,
            candidate_config.project_trusted,
        ) {
            Ok(ctx) => ctx,
            Err(error) => {
                candidates.push(Candidate {
                    index,
                    text: String::new(),
                    changes: Vec::new(),
                    tokens: 0,
                    error: Some(format!("cannot prepare candidate: {error:#}")),
                    score: i32::MIN,
                });
                continue;
            }
        };
        let (registry, _) =
            profile::registry_for(&candidate_config, temp.path(), provider.name(), model);
        let mut session = AgentSession::new(
            Arc::clone(&provider),
            model.to_string(),
            registry,
            candidate_ctx,
            &candidate_config,
        );
        session.set_max_budget(options.max_budget_usd);
        let mut sink = |_event| {};
        let result = tokio::time::timeout(
            Duration::from_secs(CANDIDATE_TIMEOUT_SECS),
            session.run_turn(prompt, &mut sink),
        )
        .await;
        let tokens = session
            .total_prompt_tokens()
            .saturating_add(session.total_completion_tokens());
        spent = spent.saturating_add(tokens);
        let (text, error) = match result {
            Ok(Ok(turn)) => (turn.text, None),
            Ok(Err(err)) => (String::new(), Some(format!("{err:#}"))),
            Err(_) => (
                String::new(),
                Some(format!(
                    "candidate timed out after {CANDIDATE_TIMEOUT_SECS}s"
                )),
            ),
        };
        let changes = collect_changes(&base, temp.path()).unwrap_or_default();
        let diff = render_diff(&changes);
        let score = score_candidate(&base, &changes, &diff, error.is_none());
        candidates.push(Candidate {
            index,
            text,
            changes,
            tokens,
            error,
            score,
        });
        if spent >= options.budget_tokens {
            warn!(
                spent,
                budget = options.budget_tokens,
                "best-of budget reached"
            );
            break;
        }
    }

    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.score));
    let reports: Vec<CandidateReport> = candidates
        .iter()
        .map(|candidate| CandidateReport {
            index: candidate.index,
            files: candidate
                .changes
                .iter()
                .map(|change| change.path.clone())
                .collect(),
            score: candidate.score,
            tokens: candidate.tokens,
            error: candidate.error.clone(),
        })
        .collect();

    for candidate in &candidates {
        if candidate.changes.is_empty() || candidate.error.is_some() {
            continue;
        }
        if !changes_apply(&base, &candidate.changes) {
            debug!(candidate = candidate.index, "candidate no longer applies");
            continue;
        }
        let original = capture_original(&base, &candidate.changes)?;
        apply_changes(&base, &candidate.changes)?;
        let verify = if let Some(command) = config.general.verify_command.as_deref() {
            match run_verification(ctx, command).await {
                Ok(outcome) => Some(outcome),
                Err(err) => Some(VerifyOutcome {
                    command: command.to_string(),
                    success: false,
                    detail: format!("{err:#}"),
                }),
            }
        } else {
            None
        };
        let passed = verify.as_ref().is_none_or(|outcome| outcome.success);
        if passed {
            return Ok(BestOfOutcome {
                applied: true,
                files: candidate
                    .changes
                    .iter()
                    .map(|change| change.path.clone())
                    .collect(),
                text: candidate.text.clone(),
                verify,
                reports,
            });
        }
        restore_original(&base, &original)?;
        debug!(
            candidate = candidate.index,
            "candidate failed verification; reverting"
        );
    }

    Ok(BestOfOutcome {
        applied: false,
        files: Vec::new(),
        text: String::new(),
        verify: None,
        reports,
    })
}

async fn run_verification(ctx: &ToolContext, command: &str) -> Result<VerifyOutcome> {
    let mut builder = tokio::process::Command::new(&ctx.shell);
    builder
        .arg("-c")
        .arg(command)
        .current_dir(&ctx.cwd)
        .env("NO_COLOR", "1")
        .env("TERM", "dumb");
    let output =
        crate::tools::process::run(builder, Duration::from_secs(600), ctx.max_output_bytes).await?;
    let success = output.success();
    let mut detail = String::new();
    if !output.stdout.trim().is_empty() {
        detail.push_str("stdout:\n");
        detail.push_str(output.stdout.trim());
        detail.push('\n');
    }
    if !output.stderr.trim().is_empty() {
        detail.push_str("stderr:\n");
        detail.push_str(output.stderr.trim());
        detail.push('\n');
    }
    Ok(VerifyOutcome {
        command: command.to_string(),
        success,
        detail: crate::util::text::truncate_middle(&detail, 6_000),
    })
}

fn workspace_size(root: &Path) -> Result<usize> {
    let mut count = 0;
    for entry in walk(root) {
        if entry.file_type().is_some_and(|kind| kind.is_file()) {
            count += 1;
            if count > MAX_WORKSPACE_FILES {
                break;
            }
        }
    }
    Ok(count)
}

fn walk(root: &Path) -> impl Iterator<Item = ignore::DirEntry> {
    WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            !matches!(name.as_ref(), ".git" | "target" | "node_modules" | "dist")
                || !entry.file_type().is_some_and(|kind| kind.is_dir())
        })
        .build()
        .flatten()
        .filter(|entry| {
            let path = entry.path();
            !path.to_string_lossy().contains(".palicode/cache")
        })
}

fn copy_workspace(source: &Path, destination: &Path) -> Result<usize> {
    std::fs::create_dir_all(destination)?;
    let mut count = 0;
    for entry in walk(source) {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Ok(relative) = path.strip_prefix(source) else {
            continue;
        };
        let target = destination.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(path, &target)?;
        count += 1;
    }
    Ok(count)
}

fn file_map(root: &Path) -> Result<HashMap<String, PathBuf>> {
    let mut map = HashMap::new();
    for entry in walk(root) {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        map.insert(
            relative.to_string_lossy().replace('\\', "/"),
            path.to_path_buf(),
        );
    }
    Ok(map)
}

fn collect_changes(base: &Path, candidate: &Path) -> Result<Vec<FileChange>> {
    let base_files = file_map(base)?;
    let candidate_files = file_map(candidate)?;
    let mut changes = Vec::new();
    for (path, candidate_path) in &candidate_files {
        let new = match std::fs::read(candidate_path)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
        {
            Some(text) => text,
            None => continue,
        };
        let old = base_files
            .get(path)
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok());
        if old.as_deref() != Some(new.as_str()) {
            changes.push(FileChange {
                path: path.clone(),
                old,
                new: Some(new),
            });
        }
    }
    for path in base_files.keys() {
        if !candidate_files.contains_key(path) {
            let old = std::fs::read(base_files.get(path).unwrap())
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok());
            if old.is_some() {
                changes.push(FileChange {
                    path: path.clone(),
                    old,
                    new: None,
                });
            }
        }
    }
    changes.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(changes)
}

fn render_diff(changes: &[FileChange]) -> String {
    let mut output = String::new();
    for change in changes {
        let old = change.old.as_deref().unwrap_or("");
        let new = change.new.as_deref().unwrap_or("");
        output.push_str(
            &similar::TextDiff::from_lines(old, new)
                .unified_diff()
                .context_radius(3)
                .header(&format!("a/{}", change.path), &format!("b/{}", change.path))
                .to_string(),
        );
    }
    output
}

fn score_candidate(base: &Path, changes: &[FileChange], diff: &str, ran: bool) -> i32 {
    if changes.is_empty() {
        return -1_000;
    }
    let mut score = 100;
    if !ran {
        score -= 80;
    }
    if diff.contains("<<<<<<<") || diff.contains(">>>>>>>") {
        score -= 200;
    }
    if changes
        .iter()
        .any(|change| change.path.to_ascii_lowercase().contains("test") && change.new.is_none())
    {
        score -= 80;
    }
    if !changes_apply(base, changes) {
        score -= 60;
    }
    score -= (changes.len() as i32).saturating_mul(3);
    score -= ((diff.chars().count() / 1_000) as i32).min(40);
    score
}

fn changes_apply(base: &Path, changes: &[FileChange]) -> bool {
    for change in changes {
        let current = std::fs::read(base.join(&change.path))
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok());
        if current != change.old {
            return false;
        }
    }
    true
}

fn capture_original(base: &Path, changes: &[FileChange]) -> Result<Vec<(String, Option<Vec<u8>>)>> {
    let mut original = Vec::new();
    for change in changes {
        let path = base.join(&change.path);
        original.push((change.path.clone(), std::fs::read(&path).ok()));
    }
    Ok(original)
}

fn apply_changes(base: &Path, changes: &[FileChange]) -> Result<()> {
    for change in changes {
        let path = base.join(&change.path);
        match &change.new {
            Some(new) => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                crate::util::fsio::write_atomic(&path, new.as_bytes())
                    .with_context(|| format!("cannot write {}", path.display()))?;
            }
            None => {
                if path.exists() {
                    std::fs::remove_file(&path)?;
                }
            }
        }
    }
    Ok(())
}

fn restore_original(base: &Path, original: &[(String, Option<Vec<u8>>)]) -> Result<()> {
    for (path, bytes) in original {
        let path = base.join(path);
        match bytes {
            Some(bytes) => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                crate::util::fsio::write_atomic(&path, bytes)?;
            }
            None => {
                if path.exists() {
                    std::fs::remove_file(&path)?;
                }
            }
        }
    }
    Ok(())
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn create() -> Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "palicode-best-of-{}-{}",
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::types::ProviderStream;
    use crate::provider::{ChatRequest, ChatResponse, StreamEvent, ToolCall};
    use async_trait::async_trait;
    use serde_json::json;
    use tempfile::tempdir;

    struct WriteProvider(std::sync::atomic::AtomicUsize);

    impl WriteProvider {
        fn new() -> Self {
            Self(std::sync::atomic::AtomicUsize::new(0))
        }
    }

    #[async_trait]
    impl Provider for WriteProvider {
        fn name(&self) -> &str {
            "echo"
        }

        fn base_url(&self) -> &str {
            "http://localhost"
        }

        async fn chat_stream(&self, _request: ChatRequest) -> Result<ProviderStream> {
            let call = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let response = if call == 0 {
                ChatResponse {
                    content: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "write_1".to_string(),
                        name: "write_file".to_string(),
                        arguments: json!({"path": "out.txt", "content": "candidate"}).to_string(),
                    }],
                    ..ChatResponse::default()
                }
            } else {
                ChatResponse {
                    content: "done".to_string(),
                    ..ChatResponse::default()
                }
            };
            let (tx, stream) = ProviderStream::channel(2);
            tx.send(Ok(StreamEvent::Finished(response))).await.unwrap();
            drop(tx);
            Ok(stream)
        }

        async fn list_models(&self) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn selects_candidates_by_profile_and_config() {
        let mut config = Config::default();
        assert_eq!(effective_candidates(&config, ModelProfile::Local), 3);
        assert_eq!(effective_candidates(&config, ModelProfile::Core), 1);
        config.general.best_of_n = 2;
        assert_eq!(effective_candidates(&config, ModelProfile::Local), 2);
        config.general.best_of_n = 99;
        assert_eq!(effective_candidates(&config, ModelProfile::Local), 5);
    }

    #[test]
    fn ranks_and_applies_changes() {
        let base = tempdir().unwrap();
        std::fs::write(base.path().join("a.txt"), "one\n").unwrap();
        let candidate = tempdir().unwrap();
        std::fs::write(candidate.path().join("a.txt"), "two\n").unwrap();
        let changes = collect_changes(base.path(), candidate.path()).unwrap();
        assert_eq!(changes.len(), 1);
        assert!(changes_apply(base.path(), &changes));
        let diff = render_diff(&changes);
        assert!(score_candidate(base.path(), &changes, &diff, true) > 0);
        apply_changes(base.path(), &changes).unwrap();
        assert_eq!(
            std::fs::read_to_string(base.path().join("a.txt")).unwrap(),
            "two\n"
        );
    }

    #[test]
    fn detects_conflict_markers_as_a_penalty() {
        let base = tempdir().unwrap();
        std::fs::write(base.path().join("a.txt"), "one\n").unwrap();
        let candidate = tempdir().unwrap();
        std::fs::write(candidate.path().join("a.txt"), "<<<<<<< x\n").unwrap();
        let changes = collect_changes(base.path(), candidate.path()).unwrap();
        let diff = render_diff(&changes);
        assert!(score_candidate(base.path(), &changes, &diff, true) < 0);
    }

    #[tokio::test]
    async fn applies_a_verified_candidate() {
        let dir = tempdir().unwrap();
        let config = Config::default();
        let ctx = ToolContext::from_config(dir.path(), &config.tools).unwrap();
        let provider: Arc<dyn Provider> = Arc::new(WriteProvider::new());
        let outcome = run(
            &config,
            provider,
            "echo",
            &ctx,
            "write the file",
            BestOfOptions {
                candidates: 2,
                budget_tokens: 100_000,
                max_budget_usd: None,
            },
        )
        .await
        .unwrap();
        assert!(outcome.applied);
        assert!(outcome.files.contains(&"out.txt".to_string()));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("out.txt")).unwrap(),
            "candidate"
        );
    }
}
