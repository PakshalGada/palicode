//! Filesystem tools: read, write, edit, apply_patch, list_dir.

use super::edit_match::{self, Tier};
use super::patch::{apply_hunks, parse_unified_patch};
use super::{
    Tool, ToolContext, ToolOutput, optional_bool, optional_str, optional_u64, optional_usize,
    required_str, schema_object,
};
use crate::util::encoding::{DecodedText, decode, to_lf, with_line_endings};
use crate::util::fsio::write_atomic;
use crate::util::text::truncate_middle;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use serde_json::{Value, json};
use similar::TextDiff;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const BINARY_SNIFF_BYTES: usize = 8_000;
const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;

// ---------------------------------------------------------------------------
// read_file
// ---------------------------------------------------------------------------

pub struct ReadFile;

#[async_trait]
impl Tool for ReadFile {
    fn name(&self) -> &'static str {
        "read_file"
    }

    fn description(&self) -> &'static str {
        "Read a UTF-8 text file from the workspace. Returns line-numbered content. \
         Use offset/limit for large files. Read a file before editing it."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "path": {
                    "type": "string",
                    "description": "File path, relative to the workspace (absolute paths inside the sandbox also work)."
                },
                "offset": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "1-based line number to start at. Default 1."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 10000,
                    "description": "Maximum number of lines to return. Defaults to tools.max_read_lines."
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
        let metadata = tokio::fs::metadata(&path)
            .await
            .with_context(|| format!("cannot stat {}", ctx.display(&path)))?;
        if metadata.is_dir() {
            bail!(
                "{} is a directory; use list_dir instead",
                ctx.display(&path)
            );
        }
        if metadata.len() > MAX_FILE_BYTES {
            bail!(
                "{} is too large ({} bytes, limit {MAX_FILE_BYTES}); narrow it down with grep",
                ctx.display(&path),
                metadata.len()
            );
        }

        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(extension.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp") {
            return crate::tools::media::image_attachment(&path, ctx).await;
        }
        if matches!(extension.as_str(), "pdf" | "ipynb") {
            bail!(
                "{} is a {} file; use read_media",
                ctx.display(&path),
                extension
            );
        }

        let bytes = tokio::fs::read(&path)
            .await
            .with_context(|| format!("cannot read {}", ctx.display(&path)))?;
        if looks_binary(&bytes) {
            bail!("{} appears to be a binary file", ctx.display(&path));
        }
        let decoded =
            decode(&bytes).with_context(|| format!("cannot decode {}", ctx.display(&path)))?;
        let text = &decoded.text;
        ctx.files.lock().unwrap().record(&path, &bytes);
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        if total == 0 {
            return Ok(ToolOutput::text(format!("{} is empty", ctx.display(&path))));
        }

        let start = optional_u64(&args, "offset")?.unwrap_or(1).max(1) as usize;
        let limit = optional_usize(&args, "limit")?
            .unwrap_or(ctx.max_read_lines)
            .clamp(1, 10_000);

        if start > total {
            bail!(
                "offset {start} is past the end of {} ({total} lines)",
                ctx.display(&path)
            );
        }

        let end = start.saturating_sub(1).saturating_add(limit).min(total);
        let mut output = String::new();
        for (index, line) in lines[start - 1..end].iter().enumerate() {
            let number = start + index;
            writeln!(&mut output, "{number:>6}\t{line}")?;
        }
        if end < total {
            writeln!(
                &mut output,
                "... ({} more lines; continue with offset={})",
                total - end,
                end + 1
            )?;
        }

        Ok(ToolOutput::text(truncate_middle(
            &output,
            ctx.max_output_bytes,
        )))
    }
}

// ---------------------------------------------------------------------------
// write_file
// ---------------------------------------------------------------------------

pub struct WriteFile;

#[async_trait]
impl Tool for WriteFile {
    fn name(&self) -> &'static str {
        "write_file"
    }

    fn description(&self) -> &'static str {
        "Create or overwrite a text file with the given content. Parent directories are created \
         by default. For targeted changes prefer edit_file or apply_patch."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "path": {"type": "string", "description": "File path, relative to the workspace."},
                "content": {"type": "string", "description": "Complete file content."},
                "create_dirs": {
                    "type": "boolean",
                    "description": "Create missing parent directories. Default true."
                }
            }),
            &["path", "content"],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let path = ctx.resolve(required_str(&args, "path")?)?;
        let content = required_str(&args, "content")?;
        let create_dirs = optional_bool(&args, "create_dirs", true)?;

        if path.is_dir() {
            bail!("{} is a directory", ctx.display(&path));
        }
        let existed = path.exists();
        let display = ctx.display(&path);
        let previous = if existed {
            let bytes = tokio::fs::read(&path)
                .await
                .with_context(|| format!("cannot read {display}"))?;
            if looks_binary(&bytes) {
                bail!("{display} appears to be a binary file");
            }
            super::file_history::note_mutation(&ctx.history, &path, Some(&bytes));
            ctx.files
                .lock()
                .unwrap()
                .require_read(&path, &display, &bytes)?;
            Some(
                decode(&bytes)
                    .with_context(|| format!("cannot decode {display}"))?
                    .text,
            )
        } else {
            super::file_history::note_mutation(&ctx.history, &path, None);
            Some(String::new())
        };

        if let Some(parent) = path.parent()
            && !parent.exists()
        {
            if create_dirs {
                tokio::fs::create_dir_all(parent)
                    .await
                    .with_context(|| format!("cannot create {}", ctx.display(parent)))?;
            } else {
                bail!(
                    "parent directory {} does not exist (set create_dirs=true)",
                    ctx.display(parent)
                );
            }
        }

        let bytes = if existed {
            let raw = tokio::fs::read(&path)
                .await
                .with_context(|| format!("cannot read {display}"))?;
            let decoded = decode(&raw).with_context(|| format!("cannot decode {display}"))?;
            let content = if decoded.uses_crlf() {
                with_line_endings(&to_lf(content), true)
            } else {
                content.to_string()
            };
            decoded.encode(&content)
        } else {
            content.as_bytes().to_vec()
        };
        write_atomic(&path, &bytes).with_context(|| format!("cannot write {}", display))?;
        ctx.files.lock().unwrap().record(&path, &bytes);

        let lines = content.lines().count();
        let output = ToolOutput::text(format!(
            "{} {} ({} bytes, {} lines)",
            if existed { "Overwrote" } else { "Created" },
            display,
            content.len(),
            lines
        ));
        Ok(match previous {
            Some(previous) if content.len() <= 512 * 1024 => {
                output.with_diff(unified_diff(&previous, content, &display, !existed))
            }
            _ => output,
        })
    }
}

// ---------------------------------------------------------------------------
// edit_file
// ---------------------------------------------------------------------------

pub struct EditFile;

#[async_trait]
impl Tool for EditFile {
    fn name(&self) -> &'static str {
        "edit_file"
    }

    fn description(&self) -> &'static str {
        "Replace an exact string in a text file. old_string must match exactly and uniquely \
         (including whitespace); pass replace_all=true to change every occurrence. Matching \
         tolerates trailing whitespace and typographic quotes/dashes, and failures show the \
         closest match. Returns a diff."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "path": {"type": "string", "description": "File path, relative to the workspace."},
                "old_string": {
                    "type": "string",
                    "description": "Exact text to replace. Include enough surrounding context to be unique."
                },
                "new_string": {"type": "string", "description": "Replacement text (may be empty to delete)."},
                "replace_all": {
                    "type": "boolean",
                    "description": "Replace every occurrence instead of requiring a unique match. Default false."
                }
            }),
            &["path", "old_string", "new_string"],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let path = ctx.resolve(required_str(&args, "path")?)?;
        let old_string = required_str(&args, "old_string")?;
        let new_string = required_str(&args, "new_string")?;
        let replace_all = optional_bool(&args, "replace_all", false)?;

        if old_string.is_empty() {
            bail!("old_string must not be empty");
        }
        if old_string == new_string {
            bail!("old_string and new_string are identical");
        }

        let display = ctx.display(&path);
        let bytes = tokio::fs::read(&path)
            .await
            .with_context(|| format!("cannot read {display}"))?;
        if looks_binary(&bytes) {
            bail!("{display} appears to be a binary file");
        }
        super::file_history::note_mutation(&ctx.history, &path, Some(&bytes));
        ctx.files
            .lock()
            .unwrap()
            .require_read(&path, &display, &bytes)?;
        let decoded = decode(&bytes).with_context(|| format!("cannot decode {display}"))?;
        let original = to_lf(&decoded.text);
        let old_string = to_lf(old_string);
        let new_string = to_lf(new_string);

        let applied = edit_match::apply(&original, &old_string, &new_string, replace_all)
            .map_err(|err| anyhow::anyhow!("{err} (in {display})"))?;
        let occurrences = applied.occurrences;
        let updated = applied.text;

        let crlf = decoded.uses_crlf();
        let written = with_line_endings(&updated, crlf);
        let encoded = decoded.encode(&written);
        write_atomic(&path, &encoded).with_context(|| format!("cannot write {display}"))?;
        ctx.files.lock().unwrap().record(&path, &encoded);

        let (added, removed) = count_changed_lines(&original, &updated);
        let unified = unified_diff(&original, &updated, &display, false);

        let tier_note = match applied.tier {
            Tier::Exact => String::new(),
            Tier::TrimmedLines => " (matched after trailing-whitespace normalization)".to_string(),
            Tier::Folded => " (matched after typographic-character normalization)".to_string(),
        };
        let mut output = format!(
            "Edited {display} (+{added} -{removed}, {occurrences} match{}){tier_note}\n{}",
            if occurrences == 1 { "" } else { "es" },
            truncate_middle(&unified, 8_000)
        );
        if output.len() > ctx.max_output_bytes {
            output = truncate_middle(&output, ctx.max_output_bytes);
        }
        Ok(ToolOutput::text(output).with_diff(unified))
    }
}

fn count_changed_lines(old: &str, new: &str) -> (usize, usize) {
    let mut added = 0usize;
    let mut removed = 0usize;
    for change in TextDiff::from_lines(old, new).iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => added += 1,
            similar::ChangeTag::Delete => removed += 1,
            similar::ChangeTag::Equal => {}
        }
    }
    (added, removed)
}

// ---------------------------------------------------------------------------
// multi_edit
// ---------------------------------------------------------------------------

pub struct MultiEdit;

#[async_trait]
impl Tool for MultiEdit {
    fn name(&self) -> &'static str {
        "multi_edit"
    }

    fn description(&self) -> &'static str {
        "Apply several exact-string replacements to one file in order, with a single \
         read-before-edit check and one combined diff. Prefer this over repeated edit_file calls."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "path": {"type": "string", "description": "File to edit."},
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "properties": {
                            "old_string": {"type": "string"},
                            "new_string": {"type": "string"},
                            "replace_all": {"type": "boolean"}
                        },
                        "required": ["old_string", "new_string"],
                        "additionalProperties": false
                    }
                }
            }),
            &["path", "edits"],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let path = ctx.resolve(required_str(&args, "path")?)?;
        let edits = args
            .get("edits")
            .and_then(Value::as_array)
            .with_context(|| "edits must be a non-empty array")?;
        if edits.is_empty() {
            bail!("edits must not be empty");
        }
        let display = ctx.display(&path);
        let bytes = tokio::fs::read(&path)
            .await
            .with_context(|| format!("cannot read {display}"))?;
        if looks_binary(&bytes) {
            bail!("{display} appears to be a binary file");
        }
        super::file_history::note_mutation(&ctx.history, &path, Some(&bytes));
        ctx.files
            .lock()
            .unwrap()
            .require_read(&path, &display, &bytes)?;
        let decoded = decode(&bytes).with_context(|| format!("cannot decode {display}"))?;
        let original = to_lf(&decoded.text);

        let mut parsed: Vec<(String, String, bool)> = Vec::with_capacity(edits.len());
        for (index, edit) in edits.iter().enumerate() {
            let old = edit
                .get("old_string")
                .and_then(Value::as_str)
                .with_context(|| format!("edits[{index}].old_string is required"))?;
            let new = edit
                .get("new_string")
                .and_then(Value::as_str)
                .with_context(|| format!("edits[{index}].new_string is required"))?;
            if old.is_empty() {
                bail!("edits[{index}].old_string must not be empty");
            }
            let replace_all = edit
                .get("replace_all")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            parsed.push((to_lf(old), to_lf(new), replace_all));
        }

        let (updated, tiers) = edit_match::apply_all(original.clone(), &parsed)
            .map_err(|err| anyhow::anyhow!("{err} (in {display})"))?;
        let written = with_line_endings(&updated, decoded.uses_crlf());
        let encoded = decoded.encode(&written);
        write_atomic(&path, &encoded).with_context(|| format!("cannot write {display}"))?;
        ctx.files.lock().unwrap().record(&path, &encoded);

        let exact = tiers.iter().all(|tier| *tier == Tier::Exact);
        let note = if exact {
            String::new()
        } else {
            " (some edits matched with whitespace/typographic normalization)".to_string()
        };
        let diff = unified_diff(&original, &updated, &display, false);
        Ok(ToolOutput::text(format!(
            "Edited {display} with {} replacement(s){note}\n{}",
            parsed.len(),
            truncate_middle(&diff, 8_000)
        ))
        .with_diff(diff))
    }
}

// ---------------------------------------------------------------------------
// apply_patch
// ---------------------------------------------------------------------------

pub struct ApplyPatch;

#[async_trait]
impl Tool for ApplyPatch {
    fn name(&self) -> &'static str {
        "apply_patch"
    }

    fn description(&self) -> &'static str {
        "Apply a unified diff to one or more workspace files. Supports updates, new files \
         (--- /dev/null), deletions (+++ /dev/null), renames (old != new or git rename \
         headers) and chmod via new file mode. All files are applied as one atomic batch; \
         set dry_run=true to preview. Prefer this for multi-file edits."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "patch": {
                    "type": "string",
                    "description": "Unified diff text with '--- ' / '+++ ' headers and @@ hunks. Paths are relative to the workspace."
                },
                "dry_run": {
                    "type": "boolean",
                    "description": "Validate and report what would change without writing. Default false."
                }
            }),
            &["patch"],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let patch_text = required_str(&args, "patch")?;
        let dry_run = optional_bool(&args, "dry_run", false)?;
        let files = parse_unified_patch(patch_text)?;

        enum Action {
            Create(String, Option<u32>),
            Update(Vec<u8>, Option<u32>),
            Rename {
                target: PathBuf,
                content: Vec<u8>,
                mode: Option<u32>,
            },
            Delete,
        }

        struct Pending {
            path: PathBuf,
            display: String,
            hunks: usize,
            action: Action,
        }

        let mut pending = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();

        for file in files {
            enum Kind<'a> {
                Create,
                Delete,
                Update,
                Rename(&'a str),
            }

            let (kind, raw_target) = match (&file.old_path, &file.new_path) {
                (None, Some(new)) => (Kind::Create, new.as_str()),
                (Some(old), None) => (Kind::Delete, old.as_str()),
                (Some(old), Some(new)) if old == new => (Kind::Update, new.as_str()),
                (Some(old), Some(new)) if file.hunks.is_empty() => {
                    (Kind::Rename(new), old.as_str())
                }
                (Some(old), Some(new)) => (Kind::Rename(new), old.as_str()),
                (None, None) => bail!("patch has neither an old nor a new path"),
            };

            let path = ctx.resolve(raw_target)?;
            if !seen.insert(path.clone()) {
                bail!("patch touches {} more than once", ctx.display(&path));
            }
            let display = ctx.display(&path);
            let hunks = file.hunks.len();
            let new_mode = file.new_mode;

            match kind {
                Kind::Create => {
                    if path.exists() {
                        bail!("cannot create {display}: it already exists");
                    }
                    let content = apply_hunks("", &file.hunks)?;
                    super::file_history::note_mutation(&ctx.history, &path, None);
                    pending.push(Pending {
                        path,
                        display,
                        hunks,
                        action: Action::Create(content, new_mode),
                    });
                }
                Kind::Delete => {
                    let decoded = read_for_edit(&path, ctx).await?;
                    let original = to_lf(&decoded.text);
                    if !file.hunks.is_empty() {
                        let result = apply_hunks(&original, &file.hunks)
                            .with_context(|| format!("cannot apply deletion patch to {display}"))?;
                        if !result.trim().is_empty() {
                            bail!(
                                "deletion patch for {display} did not remove the whole file; refusing to delete"
                            );
                        }
                    }
                    let raw = tokio::fs::read(&path)
                        .await
                        .with_context(|| format!("cannot read {display}"))?;
                    super::file_history::note_mutation(&ctx.history, &path, Some(&raw));
                    pending.push(Pending {
                        path,
                        display,
                        hunks,
                        action: Action::Delete,
                    });
                }
                Kind::Rename(target) => {
                    if !path.exists() {
                        bail!("cannot rename {display}: it does not exist");
                    }
                    let target = ctx.resolve(target)?;
                    let target_display = ctx.display(&target);
                    let decoded = read_for_edit(&path, ctx).await?;
                    let original = to_lf(&decoded.text);
                    let content: Vec<u8> = if hunks == 0 {
                        // Pure rename: carry the bytes through untouched.
                        tokio::fs::read(&path)
                            .await
                            .with_context(|| format!("cannot read {display}"))?
                    } else {
                        let applied = apply_hunks(&original, &file.hunks)
                            .with_context(|| format!("cannot apply patch to {display}"))?;
                        decoded.encode(&with_line_endings(&applied, decoded.uses_crlf()))
                    };
                    let raw = tokio::fs::read(&path)
                        .await
                        .with_context(|| format!("cannot read {display}"))?;
                    super::file_history::note_mutation(&ctx.history, &path, Some(&raw));
                    super::file_history::note_mutation(&ctx.history, &target, None);
                    pending.push(Pending {
                        path,
                        display: format!("{display} -> {target_display}"),
                        hunks,
                        action: Action::Rename {
                            target,
                            content,
                            mode: new_mode,
                        },
                    });
                }
                Kind::Update => {
                    let decoded = read_for_edit(&path, ctx).await?;
                    let original = to_lf(&decoded.text);
                    let content = apply_hunks(&original, &file.hunks)
                        .with_context(|| format!("cannot apply patch to {display}"))?;
                    let content = with_line_endings(&content, decoded.uses_crlf());
                    let bytes = decoded.encode(&content);
                    let raw = tokio::fs::read(&path)
                        .await
                        .with_context(|| format!("cannot read {display}"))?;
                    super::file_history::note_mutation(&ctx.history, &path, Some(&raw));
                    pending.push(Pending {
                        path,
                        display,
                        hunks,
                        action: Action::Update(bytes, new_mode),
                    });
                }
            }
        }

        let mut report = String::from(if dry_run {
            "Dry run (nothing written):\n"
        } else {
            "Applied patch:\n"
        });
        for item in pending {
            match item.action {
                Action::Create(content, mode) => {
                    if let Some(parent) = item.path.parent() {
                        tokio::fs::create_dir_all(parent)
                            .await
                            .with_context(|| format!("cannot create {}", ctx.display(parent)))?;
                    }
                    if !dry_run {
                        write_atomic(&item.path, content.as_bytes())
                            .with_context(|| format!("cannot write {}", item.display))?;
                        apply_mode(&item.path, mode, ctx).await?;
                        ctx.files
                            .lock()
                            .unwrap()
                            .record(&item.path, content.as_bytes());
                    }
                    writeln!(
                        &mut report,
                        "A {} ({} hunk{}){}",
                        item.display,
                        item.hunks,
                        plural(item.hunks),
                        mode_note(mode, dry_run),
                    )?;
                }
                Action::Update(content, mode) => {
                    if !dry_run {
                        write_atomic(&item.path, &content)
                            .with_context(|| format!("cannot write {}", item.display))?;
                        apply_mode(&item.path, mode, ctx).await?;
                        ctx.files.lock().unwrap().record(&item.path, &content);
                    }
                    writeln!(
                        &mut report,
                        "M {} ({} hunk{}){}",
                        item.display,
                        item.hunks,
                        plural(item.hunks),
                        mode_note(mode, dry_run),
                    )?;
                }
                Action::Rename {
                    target,
                    content,
                    mode,
                } => {
                    let target_display = ctx.display(&target);
                    if !dry_run {
                        write_atomic(&target, &content)
                            .with_context(|| format!("cannot write {}", target_display))?;
                        apply_mode(&target, mode, ctx).await?;
                        tokio::fs::remove_file(&item.path)
                            .await
                            .with_context(|| format!("cannot remove {}", item.path.display()))?;
                        ctx.files.lock().unwrap().remove(&item.path);
                        ctx.files.lock().unwrap().record(&target, &content);
                    }
                    writeln!(
                        &mut report,
                        "R {}{}",
                        item.display,
                        mode_note(mode, dry_run),
                    )?;
                }
                Action::Delete => {
                    if !dry_run {
                        tokio::fs::remove_file(&item.path)
                            .await
                            .with_context(|| format!("cannot delete {}", item.display))?;
                        ctx.files.lock().unwrap().remove(&item.path);
                    }
                    writeln!(&mut report, "D {}", item.display)?;
                }
            }
        }

        Ok(ToolOutput::text(report).with_diff(patch_text))
    }
}

/// chmod the file when the patch requests a mode; ignored on non-unix.
async fn apply_mode(path: &Path, mode: Option<u32>, ctx: &ToolContext) -> Result<()> {
    let Some(mode) = mode else { return Ok(()) };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::Permissions::from_mode(mode & 0o7777);
        tokio::fs::set_permissions(path, permissions)
            .await
            .with_context(|| format!("cannot chmod {}", ctx.display(path)))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, ctx);
    }
    Ok(())
}

fn mode_note(mode: Option<u32>, dry_run: bool) -> String {
    mode.map(|mode| {
        if dry_run {
            format!(" (mode {mode:o})")
        } else {
            format!(" (chmod {mode:o})")
        }
    })
    .unwrap_or_default()
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

fn unified_diff(old: &str, new: &str, display: &str, created: bool) -> String {
    let old_header = if created {
        "/dev/null".to_string()
    } else {
        format!("a/{display}")
    };
    let new_header = format!("b/{display}");
    TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header(&old_header, &new_header)
        .to_string()
}

async fn read_for_edit(path: &Path, ctx: &ToolContext) -> Result<DecodedText> {
    let display = ctx.display(path);
    let bytes = tokio::fs::read(path)
        .await
        .with_context(|| format!("cannot read {display}"))?;
    if looks_binary(&bytes) {
        bail!("{display} appears to be a binary file");
    }
    ctx.files
        .lock()
        .unwrap()
        .require_read(path, &display, &bytes)?;
    decode(&bytes).with_context(|| format!("cannot decode {display}"))
}

fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(BINARY_SNIFF_BYTES).any(|byte| *byte == 0)
}

// ---------------------------------------------------------------------------
// list_dir
// ---------------------------------------------------------------------------

pub struct ListDir;

#[async_trait]
impl Tool for ListDir {
    fn name(&self) -> &'static str {
        "list_dir"
    }

    fn description(&self) -> &'static str {
        "List files and directories under a workspace path. Honors .gitignore (unless \
         ignored=true), respects depth and entry limits, and skips .git and hidden entries \
         by default. Supports kind and exclude filters and path/mtime sorting."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "path": {"type": "string", "description": "Directory path. Defaults to the workspace root."},
                "depth": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 5,
                    "description": "Recursion depth. Default 1."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 2000,
                    "description": "Maximum entries to return. Default 200."
                },
                "hidden": {"type": "boolean", "description": "Include dotfiles. Default false."},
                "kind": {
                    "type": "string",
                    "enum": ["file", "dir", "both"],
                    "description": "Only list files or directories. Default both."
                },
                "exclude": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Glob patterns to skip, e.g. 'target/**'."
                },
                "sort": {
                    "type": "string",
                    "enum": ["path", "mtime"],
                    "description": "Sort by path (default, dirs first) or modification time (newest first)."
                },
                "ignored": {
                    "type": "boolean",
                    "description": "Include entries ignored by .gitignore. Default false."
                }
            }),
            &[],
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let base = match optional_str(&args, "path").filter(|path| !path.trim().is_empty()) {
            Some(path) => ctx.resolve(path)?,
            None => ctx.cwd.clone(),
        };
        let metadata = tokio::fs::metadata(&base)
            .await
            .with_context(|| format!("cannot stat {}", ctx.display(&base)))?;
        if metadata.is_file() {
            return Ok(ToolOutput::text(format!(
                "f {} ({} bytes)",
                ctx.display(&base),
                metadata.len()
            )));
        }
        if !metadata.is_dir() {
            bail!("{} is not a directory", ctx.display(&base));
        }

        let depth = optional_usize(&args, "depth")?.unwrap_or(1).clamp(1, 5);
        let limit = optional_usize(&args, "limit")?
            .unwrap_or(200)
            .clamp(1, 2_000);
        let hidden = optional_bool(&args, "hidden", false)?;
        let ignored = optional_bool(&args, "ignored", false)?;
        let kind = optional_str(&args, "kind").unwrap_or("both").to_string();
        match kind.as_str() {
            "file" | "dir" | "both" => {}
            other => bail!("kind must be file, dir, or both (got '{other}')"),
        }
        let sort = optional_str(&args, "sort").unwrap_or("path").to_string();
        match sort.as_str() {
            "path" | "mtime" => {}
            other => bail!("sort must be path or mtime (got '{other}')"),
        }
        let excludes = optional_str_array(&args, "exclude")?;
        let exclude_matchers = build_glob_matchers(&excludes, "exclude")?;

        struct Row {
            relative: String,
            line: String,
            is_dir: bool,
            modified: Option<std::time::SystemTime>,
        }

        let mut rows: Vec<Row> = Vec::new();

        let walker = WalkBuilder::new(&base)
            .max_depth(Some(depth))
            .follow_links(false)
            .hidden(!hidden)
            .git_ignore(!ignored)
            .git_global(!ignored)
            .git_exclude(!ignored)
            .require_git(false)
            .build();

        for entry in walker.flatten() {
            if entry.depth() == 0 {
                continue;
            }
            if entry.file_name().to_string_lossy() == ".git" {
                continue;
            }
            if rows.len() > limit {
                break;
            }
            let relative_path = entry.path().strip_prefix(&base).unwrap_or(entry.path());
            let relative = relative_path.display().to_string();
            if exclude_matchers.iter().any(|matcher| {
                glob_path_matches(matcher, relative_path)
                    || entry
                        .file_name()
                        .to_str()
                        .map(|name| matcher.is_match(name))
                        .unwrap_or(false)
            }) {
                continue;
            }
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            if kind == "file" && is_dir {
                continue;
            }
            if kind == "dir" && !is_dir {
                continue;
            }
            let entry_metadata = entry.metadata();
            let size = entry_metadata.as_ref().map(|meta| meta.len()).unwrap_or(0);
            let modified = entry_metadata.ok().and_then(|meta| meta.modified().ok());
            let indent = "  ".repeat(entry.depth().saturating_sub(1));
            let name = entry.file_name().to_string_lossy();
            let line = if is_dir {
                format!("{indent}{name}/")
            } else {
                format!("{indent}{name}  ({})", human_size(size))
            };
            rows.push(Row {
                relative,
                line,
                is_dir,
                modified,
            });
        }

        match sort.as_str() {
            "mtime" => rows.sort_by(|a, b| {
                b.modified
                    .cmp(&a.modified)
                    .then_with(|| a.relative.cmp(&b.relative))
            }),
            _ => rows.sort_by(|a, b| {
                a.relative
                    .cmp(&b.relative)
                    .then_with(|| b.is_dir.cmp(&a.is_dir))
            }),
        }

        let mut output = String::new();
        for row in rows.iter().take(limit) {
            writeln!(&mut output, "{}", row.line)?;
        }
        if rows.is_empty() {
            output.push_str("(no visible entries)");
        } else if rows.len() > limit {
            writeln!(
                &mut output,
                "... (entry limit {limit} reached; narrow the path or depth)"
            )?;
        }

        Ok(ToolOutput::text(output))
    }
}

fn optional_str_array(args: &Value, key: &str) -> Result<Vec<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(single)) => Ok(vec![single.clone()]),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .with_context(|| format!("{key} entries must be strings"))
            })
            .collect(),
        Some(other) => bail!("argument '{key}' must be a string or array of strings, got {other}"),
    }
}

fn build_glob_matchers(patterns: &[String], what: &str) -> Result<Vec<GlobMatcher>> {
    patterns
        .iter()
        .map(|pattern| build_exclude_glob(pattern, what))
        .collect()
}

fn build_exclude_glob(pattern: &str, what: &str) -> Result<GlobMatcher> {
    GlobBuilder::new(pattern)
        .literal_separator(false)
        .backslash_escape(false)
        .build()
        .with_context(|| format!("invalid {what} glob pattern '{pattern}'"))
        .map(|glob| glob.compile_matcher())
}

fn glob_path_matches(matcher: &GlobMatcher, path: &Path) -> bool {
    if matcher.is_match(path) {
        return true;
    }
    path.to_str()
        .map(|candidate| matcher.is_match(candidate))
        .unwrap_or(false)
}

fn human_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let bytes_f = bytes as f64;
    if bytes_f >= GB {
        format!("{:.1}G", bytes_f / GB)
    } else if bytes_f >= MB {
        format!("{:.1}M", bytes_f / MB)
    } else if bytes_f >= KB {
        format!("{:.1}K", bytes_f / KB)
    } else {
        format!("{bytes}B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ToolsConfig;
    use serde_json::json;
    use tempfile::tempdir;

    fn context(root: &Path) -> ToolContext {
        ToolContext::from_config(root, &ToolsConfig::default()).unwrap()
    }

    #[tokio::test]
    async fn writes_reads_and_edits() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());

        WriteFile
            .execute(json!({"path": "src/a.txt", "content": "one\ntwo\n"}), &ctx)
            .await
            .unwrap();
        let read = ReadFile
            .execute(json!({"path": "src/a.txt"}), &ctx)
            .await
            .unwrap();
        assert!(read.content.contains("1\tone"));
        assert!(read.content.contains("2\ttwo"));

        let edited = EditFile
            .execute(
                json!({"path": "src/a.txt", "old_string": "two", "new_string": "TWO"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(edited.content.contains("+1 -1"));
        assert!(edited.content.contains("+TWO"));
    }

    #[tokio::test]
    async fn created_file_diff_uses_dev_null() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let output = WriteFile
            .execute(json!({"path": "new.txt", "content": "hi\n"}), &ctx)
            .await
            .unwrap();
        let diff = output.diff.unwrap();
        assert!(diff.starts_with("--- /dev/null"), "diff was: {diff}");
        assert!(diff.contains("+++ b/new.txt"));
    }

    #[tokio::test]
    async fn edit_requires_unique_match() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        std::fs::write(dir.path().join("a.txt"), "x\nx\n").unwrap();
        ReadFile
            .execute(json!({"path": "a.txt"}), &ctx)
            .await
            .unwrap();
        let err = EditFile
            .execute(
                json!({"path": "a.txt", "old_string": "x", "new_string": "y"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("2 places"), "error was: {err:#}");
    }

    #[tokio::test]
    async fn applies_update_create_and_delete_in_one_patch() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.path().join("gone.txt"), "bye\n").unwrap();
        ReadFile
            .execute(json!({"path": "a.txt"}), &ctx)
            .await
            .unwrap();
        ReadFile
            .execute(json!({"path": "gone.txt"}), &ctx)
            .await
            .unwrap();

        let patch = r#"--- a/a.txt
+++ b/a.txt
@@ -1,2 +1,2 @@
 one
-two
+TWO
--- /dev/null
+++ b/new.txt
@@ -0,0 +1,1 @@
+hi
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
"#;
        ApplyPatch
            .execute(json!({"patch": patch}), &ctx)
            .await
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "one\nTWO\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("new.txt")).unwrap(),
            "hi\n"
        );
        assert!(!dir.path().join("gone.txt").exists());
    }

    #[tokio::test]
    async fn apply_patch_refuses_to_overwrite_on_create() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        std::fs::write(dir.path().join("exists.txt"), "hello\n").unwrap();
        let patch = "--- /dev/null\n+++ b/exists.txt\n@@ -0,0 +1 @@\n+new\n";
        let err = ApplyPatch
            .execute(json!({"patch": patch}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already exists"));
    }

    #[tokio::test]
    async fn lists_directories_with_depth() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/nested")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.path().join("README.md"), "hi\n").unwrap();
        let ctx = context(dir.path());

        let listing = ListDir.execute(json!({"depth": 2}), &ctx).await.unwrap();
        assert!(listing.content.contains("README.md"));
        assert!(listing.content.contains("src/"));
        assert!(listing.content.contains("main.rs"));
        assert!(listing.content.contains("nested/"));

        let shallow = ListDir.execute(json!({"depth": 1}), &ctx).await.unwrap();
        assert!(shallow.content.contains("src/"));
        assert!(!shallow.content.contains("main.rs"));
    }

    #[tokio::test]
    async fn edit_requires_a_prior_read_and_rejects_stale_files() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let error = EditFile
            .execute(
                json!({"path": "a.txt", "old_string": "one", "new_string": "two"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("read with read_file"));

        ReadFile
            .execute(json!({"path": "a.txt"}), &ctx)
            .await
            .unwrap();
        std::fs::write(dir.path().join("a.txt"), "changed\n").unwrap();
        let error = EditFile
            .execute(
                json!({"path": "a.txt", "old_string": "changed", "new_string": "two"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("stale edit rejected"));
    }

    #[tokio::test]
    async fn multi_edit_applies_in_order() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        std::fs::write(dir.path().join("a.txt"), "alpha\nbeta\n").unwrap();
        ReadFile
            .execute(json!({"path": "a.txt"}), &ctx)
            .await
            .unwrap();
        let output = MultiEdit
            .execute(
                json!({
                    "path": "a.txt",
                    "edits": [
                        {"old_string": "alpha", "new_string": "gamma"},
                        {"old_string": "beta", "new_string": "delta"}
                    ]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(output.content.contains("2 replacement"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "gamma\ndelta\n"
        );
    }

    #[tokio::test]
    async fn preserves_crlf_and_utf8_bom() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(b"one\r\ntwo\r\n");
        std::fs::write(dir.path().join("a.txt"), &bytes).unwrap();
        ReadFile
            .execute(json!({"path": "a.txt"}), &ctx)
            .await
            .unwrap();
        EditFile
            .execute(
                json!({"path": "a.txt", "old_string": "two\n", "new_string": "TWO\n"}),
                &ctx,
            )
            .await
            .unwrap();
        let written = std::fs::read(dir.path().join("a.txt")).unwrap();
        assert!(written.starts_with(&[0xEF, 0xBB, 0xBF]));
        assert_eq!(&written[3..], b"one\r\nTWO\r\n");
    }

    #[tokio::test]
    async fn read_file_offset_and_limit() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        std::fs::write(dir.path().join("a.txt"), "1\n2\n3\n4\n").unwrap();
        let output = ReadFile
            .execute(json!({"path": "a.txt", "offset": 2, "limit": 2}), &ctx)
            .await
            .unwrap();
        assert!(output.content.contains("2\t2"));
        assert!(output.content.contains("3\t3"));
        assert!(!output.content.contains("1\t1"));
        assert!(output.content.contains("more lines"));
    }

    #[tokio::test]
    async fn applies_renames_and_file_modes() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        std::fs::write(dir.path().join("old.txt"), "content\n").unwrap();
        ReadFile
            .execute(json!({"path": "old.txt"}), &ctx)
            .await
            .unwrap();

        // Pure rename via git headers.
        let rename = "diff --git a/old.txt b/renamed.txt\nsimilarity index 100%\nrename from old.txt\nrename to renamed.txt\n";
        let output = ApplyPatch
            .execute(json!({"patch": rename}), &ctx)
            .await
            .unwrap();
        assert!(
            output.content.contains("R old.txt -> renamed.txt"),
            "got: {}",
            output.content
        );
        assert!(!dir.path().join("old.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("renamed.txt")).unwrap(),
            "content\n"
        );

        // Rename with content change.
        ReadFile
            .execute(json!({"path": "renamed.txt"}), &ctx)
            .await
            .unwrap();
        let rename_edit = "diff --git a/renamed.txt b/final.txt\n--- a/renamed.txt\n+++ b/final.txt\n@@ -1 +1 @@\n-content\n+updated\n";
        ApplyPatch
            .execute(json!({"patch": rename_edit}), &ctx)
            .await
            .unwrap();
        assert!(!dir.path().join("renamed.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("final.txt")).unwrap(),
            "updated\n"
        );

        // chmod via new file mode.
        let script =
            "--- /dev/null\n+++ b/run.sh\nnew file mode 100755\n@@ -0,0 +1 @@\n+#!/bin/sh\n";
        ApplyPatch
            .execute(json!({"patch": script}), &ctx)
            .await
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o755);
        }
    }

    #[tokio::test]
    async fn dry_run_reports_without_writing() {
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        ReadFile
            .execute(json!({"path": "a.txt"}), &ctx)
            .await
            .unwrap();

        let patch = "--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-one\n+two\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+hi\n";
        let output = ApplyPatch
            .execute(json!({"patch": patch, "dry_run": true}), &ctx)
            .await
            .unwrap();
        assert!(
            output.content.contains("Dry run"),
            "got: {}",
            output.content
        );
        assert!(output.content.contains("A new.txt"));
        assert!(output.content.contains("M a.txt"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "one\n"
        );
        assert!(!dir.path().join("new.txt").exists());
    }

    #[tokio::test]
    async fn edits_record_history_for_rewind() {
        use crate::tools::file_history;
        let dir = tempdir().unwrap();
        let ctx = context(dir.path());
        std::fs::write(dir.path().join("a.txt"), "original\n").unwrap();
        ReadFile
            .execute(json!({"path": "a.txt"}), &ctx)
            .await
            .unwrap();
        // Simulate the session turn boundary.
        ctx.history.lock().unwrap().begin_turn();
        EditFile
            .execute(
                json!({"path": "a.txt", "old_string": "original", "new_string": "mutated"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "mutated\n"
        );
        let summary = file_history::rewind_files(&ctx.history).unwrap().unwrap();
        assert_eq!(summary.len(), 1);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "original\n"
        );
    }

    #[tokio::test]
    async fn list_dir_filters_kinds_excludes_and_gitignore() {
        use crate::tools::Tool;
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/gen")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "src/gen/\n").unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/gen/out.rs"), "").unwrap();
        std::fs::write(dir.path().join("skip.rs"), "").unwrap();
        let ctx = context(dir.path());

        let files_only = ListDir
            .execute(json!({"depth": 3, "kind": "file"}), &ctx)
            .await
            .unwrap();
        assert!(
            !files_only.content.contains("gen/"),
            "dirs leaked into kind=file: {}",
            files_only.content
        );
        assert!(files_only.content.contains("main.rs"));
        assert!(
            !files_only.content.contains("out.rs"),
            "gitignored file listed: {}",
            files_only.content
        );

        let excluded = ListDir
            .execute(
                json!({"depth": 3, "exclude": ["skip.rs"], "ignored": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            !excluded.content.contains("skip.rs"),
            "got: {}",
            excluded.content
        );
        assert!(excluded.content.contains("out.rs"));
    }
}
