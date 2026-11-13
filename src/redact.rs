//! Redaction of common secrets before transcripts are persisted or logged.

use regex::Regex;
use std::sync::OnceLock;

fn patterns() -> &'static [(Regex, &'static str)] {
    static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        vec![
            (
                Regex::new(
                    r#"(?i)\b(api[_-]?key|token|secret|password|passwd)\b(\s*[:=]\s*)["']?[A-Za-z0-9_./+\-]{8,}"#,
                )
                .unwrap(),
                "$1$2[REDACTED]",
            ),
            (
                Regex::new(r#"(?i)\b(password|passwd)\b(\s*[:=]\s*)["']?[^\s"']{4,}"#).unwrap(),
                "$1$2[REDACTED]",
            ),
            (
                Regex::new(r"(?i)\bbearer\s+[A-Za-z0-9._\-]{8,}").unwrap(),
                "Bearer [REDACTED]",
            ),
            (
                Regex::new(r"\bsk-[A-Za-z0-9]{12,}").unwrap(),
                "[REDACTED]",
            ),
            (
                Regex::new(r"\bghp_[A-Za-z0-9]{20,}").unwrap(),
                "[REDACTED]",
            ),
            (
                Regex::new(r"\bAKIA[0-9A-Z]{16}\b").unwrap(),
                "[REDACTED]",
            ),
            (
                Regex::new(r"(?i)(authorization\s*:\s*)\S+").unwrap(),
                "$1[REDACTED]",
            ),
        ]
    })
}

pub fn redact(text: &str) -> String {
    let mut output = text.to_string();
    for (pattern, replacement) in patterns() {
        output = pattern.replace_all(&output, *replacement).to_string();
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_common_tokens() {
        let text = "API_KEY=supersecret123456 password: hunter2 Authorization: Bearer abc.def.ghi sk-abcdefghijklmnop";
        let redacted = redact(text);
        assert!(!redacted.contains("supersecret123456"));
        assert!(!redacted.contains("hunter2"));
        assert!(!redacted.contains("abc.def.ghi"));
        assert!(!redacted.contains("sk-abcdefghijklmnop"));
        assert!(redacted.contains("[REDACTED]"));
    }

    #[test]
    fn leaves_normal_code_alone() {
        assert_eq!(redact("let token = 42;"), "let token = 42;");
    }
}
