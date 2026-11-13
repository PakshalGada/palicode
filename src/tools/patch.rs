//! A small, dependency-free unified-diff parser and applier.
//!
//! Supports multi-file patches, additions (`--- /dev/null`), deletions
//! (`+++ /dev/null`), and context-based hunk location with a fuzzy search.

use anyhow::{Context, Result, bail};
use regex::Regex;
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct FilePatch {
    /// `None` means the file is being created (`/dev/null` on the old side).
    pub old_path: Option<String>,
    /// `None` means the file is being deleted.
    pub new_path: Option<String>,
    /// `old mode` / `new file mode` lines, parsed from octal (e.g. 0o100644).
    pub old_mode: Option<u32>,
    /// `new mode` / `new file mode` lines, parsed from octal.
    pub new_mode: Option<u32>,
    pub hunks: Vec<Hunk>,
}

impl FilePatch {
    /// A rename with no content change (git "rename from/to" without hunks).
    pub fn is_pure_rename(&self) -> bool {
        matches!((&self.old_path, &self.new_path), (Some(old), Some(new)) if old != new)
            && self.hunks.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct Hunk {
    pub old_start: usize,
    pub old_len: usize,
    pub new_start: usize,
    pub new_len: usize,
    pub lines: Vec<HunkLine>,
}

#[derive(Debug, Clone)]
pub struct HunkLine {
    /// ' ' (context), '+' (added), or '-' (removed).
    pub kind: char,
    pub text: String,
}

/// Parse a unified diff. Prose around the patch is ignored.
pub fn parse_unified_patch(patch: &str) -> Result<Vec<FilePatch>> {
    let lines: Vec<&str> = patch.lines().collect();
    let mut files = Vec::new();
    let mut index = 0;

    while index < lines.len() {
        if let Some(section) = parse_file_section(&lines, &mut index)? {
            files.push(section);
            continue;
        }
        index += 1;
    }

    if files.is_empty() {
        bail!("no unified diff found (expected '--- ' followed by '+++ ')");
    }
    Ok(files)
}

/// Try to parse one file section starting at `*index`. On success the parsed
/// [`FilePatch`] is returned and `*index` advanced past it. Returning `Ok(None)`
/// just skips a line of prose.
fn parse_file_section(lines: &[&str], index: &mut usize) -> Result<Option<FilePatch>> {
    // Fallback paths from a "diff --git a/x b/y" line, used by pure renames.
    let mut git_old: Option<String> = None;
    let mut git_new: Option<String> = None;
    let mut old_path: Option<String> = None;
    let mut new_path: Option<String> = None;
    let mut old_mode: Option<u32> = None;
    let mut new_mode: Option<u32> = None;
    let mut hunks: Vec<Hunk> = Vec::new();
    let mut started = false;

    while *index < lines.len() {
        let line = lines[*index];

        if line.starts_with("diff --git") {
            if started {
                // Next file's banner; leave the index for the caller's loop.
                break;
            }
            let (a, b) = parse_git_paths(&line[11..]);
            git_old = a;
            git_new = b;
            *index += 1;
            continue;
        }

        if line.starts_with("--- ")
            && lines
                .get(*index + 1)
                .map(|next| next.starts_with("+++ "))
                .unwrap_or(false)
        {
            if started {
                // Next file section starts here.
                break;
            }
            old_path = parse_header_path(&line[4..]);
            new_path = parse_header_path(&lines[*index + 1][4..]);
            *index += 2;
            started = true;
            continue;
        }

        if line.starts_with("@@") {
            started = true;
            let header =
                parse_hunk_header(line).with_context(|| format!("invalid hunk header: {line}"))?;
            *index += 1;

            let mut body = Vec::new();
            while *index < lines.len() {
                let body_line = lines[*index];
                if body_line.starts_with("@@")
                    || body_line.starts_with("diff --git")
                    || (body_line.starts_with("--- ")
                        && lines
                            .get(*index + 1)
                            .map(|next| next.starts_with("+++ "))
                            .unwrap_or(false))
                {
                    break;
                }

                let Some(kind) = body_line.chars().next() else {
                    body.push(HunkLine {
                        kind: ' ',
                        text: String::new(),
                    });
                    *index += 1;
                    continue;
                };

                match kind {
                    ' ' | '+' | '-' => {
                        body.push(HunkLine {
                            kind,
                            text: body_line[1..].to_string(),
                        });
                        *index += 1;
                    }
                    '\\' => {
                        // "\ No newline at end of file" marker.
                        *index += 1;
                    }
                    _ => break,
                }
            }

            if body.is_empty() {
                bail!("empty hunk at patch line {}", *index + 1);
            }
            hunks.push(Hunk {
                old_start: header.old_start,
                old_len: header.old_len,
                new_start: header.new_start,
                new_len: header.new_len,
                lines: body,
            });
            continue;
        }

        // Metadata between hunks and headers.
        if let Some(value) = parse_metadata_line(line) {
            match value {
                Metadata::OldMode(mode) => old_mode = Some(mode),
                Metadata::NewMode(mode) => new_mode = Some(mode),
                Metadata::NewFileMode(mode) => new_mode = Some(mode),
                Metadata::RenameFrom(path) => old_path = Some(path),
                Metadata::RenameTo(path) => new_path = Some(path),
                // `index`/`similarity`/blank lines carry no action.
                _ => {}
            }
            *index += 1;
            continue;
        }

        if !started && git_old.is_none() && git_new.is_none() {
            // Prose before any section.
            *index += 1;
            continue;
        }
        if !started && hunks.is_empty() {
            // A diff --git banner appeared but nothing else; treat as
            // rename-only section when rename metadata existed, else bail.
            break;
        }
        break;
    }

    if !started {
        let has_rename = matches!((&old_path, &new_path), (Some(old), Some(new)) if old != new);
        if has_rename || old_mode.is_some() || new_mode.is_some() {
            let resolved_old = old_path.clone().or_else(|| git_old.clone());
            let resolved_new = new_path.clone().or_else(|| git_new.clone());
            match (resolved_old, resolved_new) {
                (Some(old), Some(new)) => {
                    return Ok(Some(FilePatch {
                        old_path: Some(old),
                        new_path: Some(new),
                        old_mode,
                        new_mode,
                        hunks: Vec::new(),
                    }));
                }
                _ => bail!("rename or mode change is missing a file path"),
            }
        }
        if old_path.is_some() || new_path.is_some() {
            bail!("patch section is incomplete (missing ---/+++ pair or hunks)");
        }
        return Ok(None);
    }

    let resolved_old = old_path.clone().or(git_old.clone());
    let resolved_new = new_path.clone().or(git_new.clone());
    if resolved_old.is_none() && resolved_new.is_none() {
        bail!("patch has neither an old nor a new path");
    }
    Ok(Some(FilePatch {
        old_path: resolved_old,
        new_path: resolved_new,
        old_mode,
        new_mode,
        hunks,
    }))
}

enum Metadata {
    OldMode(u32),
    NewMode(u32),
    NewFileMode(u32),
    DeletedFileMode,
    RenameFrom(String),
    RenameTo(String),
    Skip,
}

fn parse_metadata_line(line: &str) -> Option<Metadata> {
    let octal = |text: &str| -> Option<u32> {
        let value = text.trim().trim_start_matches("0");
        u32::from_str_radix(value, 8).ok()
    };
    if let Some(rest) = line.strip_prefix("old mode ") {
        return octal(rest).map(Metadata::OldMode);
    }
    if let Some(rest) = line.strip_prefix("new mode ") {
        return octal(rest).map(Metadata::NewMode);
    }
    if let Some(rest) = line.strip_prefix("new file mode ") {
        return octal(rest).map(Metadata::NewFileMode);
    }
    if let Some(rest) = line.strip_prefix("deleted file mode ") {
        return octal(rest).map(|_| Metadata::DeletedFileMode);
    }
    if let Some(rest) = line.strip_prefix("rename from ") {
        return Some(Metadata::RenameFrom(
            rest.trim().trim_matches('"').to_string(),
        ));
    }
    if let Some(rest) = line.strip_prefix("rename to ") {
        return Some(Metadata::RenameTo(
            rest.trim().trim_matches('"').to_string(),
        ));
    }
    if line.starts_with("index ")
        || line.starts_with("similarity ")
        || line.starts_with("dissimilarity ")
        || line.trim().is_empty()
    {
        return Some(Metadata::Skip);
    }
    None
}

/// Extract the a/ and b/ paths from a "diff --git a/x b/y" banner.
fn parse_git_paths(rest: &str) -> (Option<String>, Option<String>) {
    let rest = rest.trim();
    let parts: Vec<&str> = rest.split(" b/").collect();
    if parts.len() == 2 {
        let old = parts[0].strip_prefix("a/").unwrap_or(parts[0]);
        return (
            Some(old.trim_matches('"').to_string()),
            Some(parts[1].trim().trim_matches('"').to_string()),
        );
    }
    // Paths containing " b/"; fall back to splitting on the first space.
    let (first, second) = match rest.split_once(' ') {
        Some(pair) => pair,
        None => return (None, None),
    };
    (unpath(first), unpath(second))
}

fn unpath(value: &str) -> Option<String> {
    let value = value
        .trim()
        .trim_start_matches("a/")
        .trim_start_matches("b/");
    let value = value.trim_matches('"');
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

struct HunkHeader {
    old_start: usize,
    old_len: usize,
    new_start: usize,
    new_len: usize,
}

fn parse_hunk_header(line: &str) -> Result<HunkHeader> {
    static HUNK: OnceLock<Regex> = OnceLock::new();
    let regex = HUNK.get_or_init(|| {
        Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@").expect("valid regex")
    });
    let captures = regex
        .captures(line)
        .with_context(|| format!("expected '@@ -old,count +new,count @@', got '{line}'"))?;
    let number = |index: usize, default: usize| -> Result<usize> {
        match captures.get(index) {
            Some(value) => value
                .as_str()
                .parse()
                .with_context(|| format!("invalid number in hunk header '{line}'")),
            None => Ok(default),
        }
    };
    Ok(HunkHeader {
        old_start: number(1, 1)?,
        old_len: number(2, 1)?,
        new_start: number(3, 1)?,
        new_len: number(4, 1)?,
    })
}

fn parse_header_path(raw: &str) -> Option<String> {
    let raw = raw.split('\t').next().unwrap_or(raw).trim();
    if raw.is_empty() || raw == "/dev/null" {
        return None;
    }
    let raw = raw.trim_matches('"');
    let raw = raw
        .strip_prefix("a/")
        .or_else(|| raw.strip_prefix("b/"))
        .unwrap_or(raw);
    Some(raw.to_string())
}

/// Apply hunks to a file's text, returning the new text.
pub fn apply_hunks(original: &str, hunks: &[Hunk]) -> Result<String> {
    let had_trailing_newline = original.is_empty() || original.ends_with('\n');
    let mut lines: Vec<String> = if original.is_empty() {
        Vec::new()
    } else {
        original.split('\n').map(str::to_string).collect()
    };
    if original.ends_with('\n') {
        lines.pop();
    }

    let mut offset: isize = 0;
    for hunk in hunks {
        let old_seq: Vec<&str> = hunk
            .lines
            .iter()
            .filter(|line| line.kind != '+')
            .map(|line| line.text.as_str())
            .collect();
        let new_seq: Vec<String> = hunk
            .lines
            .iter()
            .filter(|line| line.kind != '-')
            .map(|line| line.text.clone())
            .collect();

        let expected = hunk.old_start.saturating_sub(1) as isize + offset;
        let found = locate(&lines, &old_seq, expected).with_context(|| {
            format!(
                "cannot apply hunk @@ -{},{} +{},{} @@",
                hunk.old_start, hunk.old_len, hunk.new_start, hunk.new_len
            )
        })?;

        lines.splice(found..found + old_seq.len(), new_seq.iter().cloned());
        let length_delta = new_seq.len() as isize - old_seq.len() as isize;
        offset = found as isize - (hunk.old_start as isize - 1) + length_delta;
    }

    let mut output = lines.join("\n");
    if !lines.is_empty() && had_trailing_newline {
        output.push('\n');
    }
    Ok(output)
}

fn locate(lines: &[String], old: &[&str], expected: isize) -> Result<usize> {
    if old.is_empty() {
        return Ok(expected.clamp(0, lines.len() as isize) as usize);
    }
    let max_start = lines.len().saturating_sub(old.len()) as isize;
    if max_start < 0 {
        bail!(
            "hunk expects {} lines but the file has only {}",
            old.len(),
            lines.len()
        );
    }

    let start = expected.clamp(0, max_start);
    if matches_at(lines, old, start as usize) {
        return Ok(start as usize);
    }
    for distance in 1..=2_000isize {
        let below = start - distance;
        if below >= 0 && matches_at(lines, old, below as usize) {
            return Ok(below as usize);
        }
        let above = start + distance;
        if above <= max_start && matches_at(lines, old, above as usize) {
            return Ok(above as usize);
        }
    }
    bail!(
        "context not found near line {} (file may have changed; re-read it)",
        expected.max(0) + 1
    )
}

fn matches_at(lines: &[String], old: &[&str], at: usize) -> bool {
    old.iter().enumerate().all(|(offset, expected)| {
        lines
            .get(at + offset)
            .map(|line| line.as_str())
            .map(|line| line == *expected)
            .unwrap_or(false)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hunk(
        old_start: usize,
        old_len: usize,
        new_start: usize,
        new_len: usize,
        lines: &[(char, &str)],
    ) -> Hunk {
        Hunk {
            old_start,
            old_len,
            new_start,
            new_len,
            lines: lines
                .iter()
                .map(|(kind, text)| HunkLine {
                    kind: *kind,
                    text: text.to_string(),
                })
                .collect(),
        }
    }

    #[test]
    fn applies_simple_update() {
        let original = "one\ntwo\nthree\n";
        let h = hunk(
            1,
            3,
            1,
            3,
            &[(' ', "one"), ('-', "two"), ('+', "TWO"), (' ', "three")],
        );
        let output = apply_hunks(original, &[h]).unwrap();
        assert_eq!(output, "one\nTWO\nthree\n");
    }

    #[test]
    fn applies_multiple_hunks_with_offset() {
        let original = "a\nb\nc\nd\ne\nf\n";
        let first = hunk(1, 2, 1, 3, &[(' ', "a"), ('+', "x"), (' ', "b")]);
        let second = hunk(5, 2, 6, 2, &[(' ', "e"), ('-', "f"), ('+', "F")]);
        let output = apply_hunks(original, &[first, second]).unwrap();
        assert_eq!(output, "a\nx\nb\nc\nd\ne\nF\n");
    }

    #[test]
    fn inserts_at_start() {
        let original = "b\nc\n";
        let h = hunk(0, 0, 1, 1, &[('+', "a")]);
        assert_eq!(apply_hunks(original, &[h]).unwrap(), "a\nb\nc\n");
    }

    #[test]
    fn preserves_missing_trailing_newline() {
        let original = "one\ntwo";
        let h = hunk(1, 2, 1, 2, &[(' ', "one"), ('-', "two"), ('+', "TWO")]);
        assert_eq!(apply_hunks(original, &[h]).unwrap(), "one\nTWO");
    }

    #[test]
    fn reports_context_mismatch() {
        let original = "one\nthree\n";
        let h = hunk(1, 2, 1, 2, &[(' ', "one"), ('-', "two"), ('+', "TWO")]);
        assert!(apply_hunks(original, &[h]).is_err());
    }

    #[test]
    fn parses_multi_file_patch() {
        let patch = r#"Here is the patch:
--- a/src/a.txt
+++ b/src/a.txt
@@ -1,2 +1,2 @@
 one
-two
+TWO
diff --git a/src/b.txt b/src/b.txt
index 111..222 100644
--- a/src/b.txt
+++ b/src/b.txt
@@ -1 +1 @@
-old
+new
"#;
        let files = parse_unified_patch(patch).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].new_path.as_deref(), Some("src/a.txt"));
        assert_eq!(files[1].hunks[0].old_start, 1);
    }

    #[test]
    fn parses_creation_and_deletion() {
        let patch = "--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,2 @@\n+hi\n+there\n";
        let files = parse_unified_patch(patch).unwrap();
        assert!(files[0].old_path.is_none());
        assert_eq!(files[0].new_path.as_deref(), Some("new.txt"));

        let deletion = "--- a/gone.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-bye\n";
        let files = parse_unified_patch(deletion).unwrap();
        assert!(files[0].new_path.is_none());
    }

    #[test]
    fn rejects_patch_without_headers() {
        assert!(parse_unified_patch("just some text").is_err());
    }

    #[test]
    fn parses_rename_metadata() {
        let patch = "diff --git a/old.txt b/new.txt\nsimilarity index 100%\nrename from old.txt\nrename to new.txt\n";
        let files = parse_unified_patch(patch).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].old_path.as_deref(), Some("old.txt"));
        assert_eq!(files[0].new_path.as_deref(), Some("new.txt"));
        assert!(files[0].hunks.is_empty());
        assert!(files[0].is_pure_rename());
    }

    #[test]
    fn parses_renamed_file_with_hunks() {
        let patch = "diff --git a/old.txt b/new.txt\n--- a/old.txt\n+++ b/new.txt\n@@ -1 +1 @@\n-old\n+new\n";
        let files = parse_unified_patch(patch).unwrap();
        assert_eq!(files[0].old_path.as_deref(), Some("old.txt"));
        assert_eq!(files[0].new_path.as_deref(), Some("new.txt"));
        assert_eq!(files[0].hunks.len(), 1);
        assert!(!files[0].is_pure_rename());
    }

    #[test]
    fn parses_mode_changes() {
        let mode_only = "diff --git a/x.sh b/x.sh\nold mode 100644\nnew mode 100755\n";
        let files = parse_unified_patch(mode_only).unwrap();
        assert_eq!(files[0].old_mode, Some(0o100644));
        assert_eq!(files[0].new_mode, Some(0o100755));
        assert!(files[0].hunks.is_empty());

        let created = "--- /dev/null\n+++ b/run.sh\nnew file mode 100755\n@@ -0,0 +1 @@\n+hi\n";
        let files = parse_unified_patch(created).unwrap();
        assert_eq!(files[0].new_mode, Some(0o100755));
        assert_eq!(files[0].old_path, None);
    }

    #[test]
    fn rejects_incomplete_rename() {
        let patch = "rename from only-old.txt\n";
        assert!(parse_unified_patch(patch).is_err());
    }
}
