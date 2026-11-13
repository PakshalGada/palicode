//! Tolerant string replacement for edit tools.
//!
//! The first tier is the exact match the model asked for. When that fails we
//! retry with progressively friendlier comparisons:
//!
//! 1. exact, byte-for-byte
//! 2. line-based match ignoring per-line trailing whitespace
//! 3. character-folded match (typographic quotes/dashes/nonbreaking spaces
//!    fold to their ASCII forms)
//!
//! When everything fails the error shows the count of near misses and the
//! most similar region so the model can correct the anchor.

use similar::TextDiff;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Exact,
    TrimmedLines,
    Folded,
}

#[derive(Debug)]
pub struct Applied {
    pub text: String,
    pub occurrences: usize,
    /// Which matching tier produced the result (for the tool report).
    pub tier: Tier,
}

/// Apply one replacement. `Err(String)` carries a diagnostic suitable for the
/// model, including a nearest-match hint when nothing matched.
pub fn apply(haystack: &str, old: &str, new: &str, replace_all: bool) -> Result<Applied, String> {
    if old.is_empty() {
        return Err("old_string must not be empty".to_string());
    }
    if old == new {
        return Err("old_string and new_string are identical".to_string());
    }

    // Tier 1: exact.
    let occurrences = haystack.matches(old).count();
    if occurrences > 0 {
        if occurrences > 1 && !replace_all {
            return Err(format!(
                "old_string matches {occurrences} places; add context or set replace_all=true"
            ));
        }
        return Ok(Applied {
            occurrences,
            tier: Tier::Exact,
            text: apply_replacement(haystack, old, new, replace_all, occurrences),
        });
    }

    if let Some(applied) = try_trimmed_lines(haystack, old, new, replace_all) {
        return Ok(applied);
    }
    if let Some(applied) = try_folded(haystack, old, new, replace_all) {
        return Ok(applied);
    }

    Err(nearest_match_hint(haystack, old))
}

fn apply_replacement(
    haystack: &str,
    old: &str,
    new: &str,
    replace_all: bool,
    _occurrences: usize,
) -> String {
    if replace_all {
        haystack.replace(old, new)
    } else {
        haystack.replacen(old, new, 1)
    }
}

/// Apply several replacements in order (multi_edit), reporting tier per edit.
pub fn apply_all(
    mut haystack: String,
    edits: &[(String, String, bool)],
) -> Result<(String, Vec<Tier>), String> {
    let mut tiers = Vec::new();
    for (index, (old, new, replace_all)) in edits.iter().enumerate() {
        let applied = apply(&haystack, old, new, *replace_all)
            .map_err(|err| format!("edit {index}: {err}"))?;
        tiers.push(applied.tier);
        haystack = applied.text;
    }
    Ok((haystack, tiers))
}

fn try_trimmed_lines(haystack: &str, old: &str, new: &str, replace_all: bool) -> Option<Applied> {
    let old_lines: Vec<&str> = old.split('\n').collect();
    if old.is_empty() || old_lines.is_empty() {
        return None;
    }
    let hay_lines: Vec<&str> = haystack.split('\n').collect();
    if old_lines.len() > hay_lines.len() {
        return None;
    }

    let mut starts = Vec::new();
    for start in 0..=(hay_lines.len() - old_lines.len()) {
        if hay_lines[start..start + old_lines.len()]
            .iter()
            .zip(&old_lines)
            .all(|(hay, old)| hay.trim_end() == old.trim_end())
        {
            starts.push(start);
        }
    }
    if starts.is_empty() || (starts.len() > 1 && !replace_all) {
        return None;
    }

    let new_lines: Vec<&str> = new.split('\n').collect();
    let mut rebuilt: Vec<&str> = Vec::with_capacity(hay_lines.len());
    let mut consumed = 0usize;
    for &at in &starts {
        rebuilt.extend_from_slice(&hay_lines[consumed..at]);
        rebuilt.extend_from_slice(&new_lines);
        consumed = at + old_lines.len();
    }
    rebuilt.extend_from_slice(&hay_lines[consumed..]);

    Some(Applied {
        text: rebuilt.join("\n"),
        occurrences: starts.len(),
        tier: Tier::TrimmedLines,
    })
}

/// Fold typographically drifted characters to their ASCII equivalents.
fn map_char(ch: char) -> Option<char> {
    match ch {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => Some('\''),
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => Some('"'),
        '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2212}' | '\u{2500}' => Some('-'),
        '\u{00A0}' | '\u{202F}' | '\u{2007}' => Some(' '),
        '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}' => None,
        other => Some(other),
    }
}

fn fold(text: &str) -> String {
    text.chars().filter_map(map_char).collect()
}

fn try_folded(haystack: &str, old: &str, new: &str, replace_all: bool) -> Option<Applied> {
    if !needs_fold(haystack, old) {
        return None;
    }
    let hay_folded: Vec<char> = fold(haystack).chars().collect();
    let old_folded: Vec<char> = fold(old).chars().collect();
    if old_folded.is_empty() {
        return None;
    }

    // Map folded haystack positions back to original char positions so the
    // replacement splices into untouched original text.
    let mut mapped: Vec<(usize, char)> = Vec::with_capacity(hay_folded.len());
    for (index, ch) in haystack.chars().enumerate() {
        if let Some(folded) = map_char(ch) {
            mapped.push((index, folded));
        }
    }

    let mut positions = Vec::new();
    let mut cursor = 0usize;
    while cursor + old_folded.len() <= mapped.len() {
        if mapped[cursor..cursor + old_folded.len()]
            .iter()
            .zip(&old_folded)
            .all(|((_, hay), old)| hay == old)
        {
            positions.push(mapped[cursor].0);
            cursor += old_folded.len();
        } else {
            cursor += 1;
        }
    }
    if positions.is_empty() || (positions.len() > 1 && !replace_all) {
        return None;
    }

    let new_chars: Vec<char> = new.chars().collect();
    let mut chars: Vec<char> = haystack.chars().collect();
    // Splice descending so earlier positions stay valid.
    let mut count = 0usize;
    for &start in positions.iter().rev() {
        chars.splice(start..start + old_folded.len(), new_chars.iter().copied());
        count += 1;
    }
    Some(Applied {
        text: chars.into_iter().collect(),
        occurrences: count,
        tier: Tier::Folded,
    })
}

/// Only bother with folding when either side contains a foldable character.
fn needs_fold(haystack: &str, old: &str) -> bool {
    old.chars().any(|ch| map_char(ch) != Some(ch))
        || haystack.chars().any(|ch| map_char(ch) != Some(ch))
}

/// Build an error that points the model at the closest region.
fn nearest_match_hint(haystack: &str, old: &str) -> String {
    let mut message = format!(
        "old_string was not found (looked for: {})",
        crate::util::text::one_line(old, 120)
    );
    if let Some(hint) = nearest_region(haystack, old) {
        message.push_str(&hint);
    }
    message
}

/// Find the most similar line and render a closest-match preview.
fn nearest_region(haystack: &str, old: &str) -> Option<String> {
    let anchor = old
        .split('\n')
        .map(str::trim_end)
        .find(|line| !line.trim().is_empty())?
        .trim()
        .to_string();
    let hay_lines: Vec<&str> = haystack.lines().collect();
    let mut best: Option<(usize, f64)> = None;
    for (index, line) in hay_lines.iter().enumerate() {
        let score = similarity(line.trim(), &anchor);
        if score >= 0.5 && best.map(|(_, top)| score > top).unwrap_or(true) {
            best = Some((index, score));
        }
    }
    let (line_index, score) = best?;
    let start = line_index.saturating_sub(1);
    let end = (line_index + 3).min(hay_lines.len());
    let mut preview = String::new();
    for (offset, line) in hay_lines[start..end].iter().enumerate() {
        preview.push_str(&format!("  {:>6}\t{}\n", start + offset + 1, line));
    }
    Some(format!(
        "\nclosest match at line {} ({score:.0}% similar):\n{preview}",
        line_index + 1
    ))
}

/// Character-level similarity in [0, 1] (2 * shared / total).
fn similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    let diff = TextDiff::from_chars(a, b);
    let mut equal = 0usize;
    let mut total = 0usize;
    for change in diff.iter_all_changes() {
        let len = change.value().chars().count();
        total += len;
        if change.tag() == similar::ChangeTag::Equal {
            equal += len;
        }
    }
    if total == 0 {
        0.0
    } else {
        2.0 * equal as f64 / total as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_replacement_wins() {
        let applied = apply("alpha\nbeta\n", "beta", "BETA", false).unwrap();
        assert_eq!(applied.text, "alpha\nBETA\n");
        assert_eq!(applied.tier, Tier::Exact);
    }

    #[test]
    fn trimmed_line_match_ignores_trailing_whitespace() {
        let applied = apply("alpha \nbeta\t\n", "alpha\nbeta", "ALPHA\nBETA", false).unwrap();
        assert_eq!(applied.text, "ALPHA\nBETA\n");
        assert_eq!(applied.tier, Tier::TrimmedLines);
    }

    #[test]
    fn folded_match_handles_typographic_drift() {
        let hay = "don’t stop — now\n";
        let applied = apply(hay, "don't stop - now", "don't stop - later", false).unwrap();
        assert_eq!(applied.tier, Tier::Folded);
        assert_eq!(applied.text, "don't stop - later\n");
    }

    #[test]
    fn folded_match_splices_by_char_position() {
        let hay = " “hi” — ok\n";
        let applied = apply(hay, "\"hi\" - ok", "\"HI\" - ok", false).unwrap();
        assert_eq!(applied.text, " \"HI\" - ok\n");
    }

    #[test]
    fn folded_replace_all_updates_every_occurrence() {
        let hay = "– x\n– x\n";
        let applied = apply(hay, "- x", "- y", true).unwrap();
        assert_eq!(applied.text, "- y\n- y\n");
        assert_eq!(applied.tier, Tier::Folded);
    }

    #[test]
    fn rejects_multi_match_without_replace_all() {
        let err = apply("x\nx\n", "x", "y", false).unwrap_err();
        assert!(err.contains("2 places"), "got: {err}");
        let applied = apply("x\nx\n", "x", "y", true).unwrap();
        assert_eq!(applied.text, "y\ny\n");
    }

    #[test]
    fn failure_reports_nearest_match() {
        let haystack = "fn main() {\n    let spark = 1;\n}\n";
        let err = apply(haystack, "let sprak", "let spark2", false).unwrap_err();
        assert!(err.contains("not found"), "got: {err}");
        assert!(
            err.contains("closest match at line 3") || err.contains("closest match at line 2"),
            "got: {err}"
        );
        assert!(err.contains("let spark = 1;"), "got: {err}");
    }

    #[test]
    fn multi_edit_applies_in_order() {
        let (text, tiers) = apply_all(
            "one\ntwo\n".to_string(),
            &[
                ("one".to_string(), "ONE".to_string(), false),
                ("two".to_string(), "TWO".to_string(), false),
            ],
        )
        .unwrap();
        assert_eq!(text, "ONE\nTWO\n");
        assert_eq!(tiers, vec![Tier::Exact, Tier::Exact]);
    }

    #[test]
    fn empty_old_string_rejected() {
        assert!(apply("abc", "", "x", false).unwrap_err().contains("empty"));
    }
}
