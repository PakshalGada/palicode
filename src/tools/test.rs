//! `test_runner`: detect the project's test framework, run it, parse failures.
//!
//! Supports Cargo, pytest, Jest, Vitest, and Go. The parser turns the raw
//! output into a compact summary plus per-failure entries with locations and
//! assertion details, then appends a truncated raw tail for context.

use super::{Tool, ToolContext, ToolOutput, optional_str, optional_u64, schema_object};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use tokio::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framework {
    Cargo,
    Pytest,
    Jest,
    Vitest,
    Go,
}

impl Framework {
    fn name(self) -> &'static str {
        match self {
            Framework::Cargo => "cargo test",
            Framework::Pytest => "pytest",
            Framework::Jest => "jest",
            Framework::Vitest => "vitest",
            Framework::Go => "go test",
        }
    }

    fn program(self) -> &'static str {
        match self {
            Framework::Cargo => "cargo",
            Framework::Pytest => "pytest",
            Framework::Jest => "npx",
            Framework::Vitest => "npx",
            Framework::Go => "go",
        }
    }

    fn args(self, filter: Option<&str>) -> Vec<String> {
        let mut args: Vec<String> = match self {
            Framework::Cargo => vec!["test".to_string(), "--color=never".to_string()],
            Framework::Pytest => vec!["-q".to_string(), "--color=no".to_string()],
            Framework::Jest => vec!["jest".to_string(), "--colors=false".to_string()],
            Framework::Vitest => vec!["vitest".to_string(), "run".to_string()],
            Framework::Go => vec!["test".to_string(), "./...".to_string()],
        };
        if let Some(filter) = filter.filter(|filter| !filter.trim().is_empty()) {
            match self {
                Framework::Cargo => {
                    args.push("--".to_string());
                    args.push(filter.to_string());
                }
                Framework::Pytest => {
                    args.push("-k".to_string());
                    args.push(filter.to_string());
                }
                Framework::Jest | Framework::Vitest => {
                    args.push("-t".to_string());
                    args.push(filter.to_string());
                }
                Framework::Go => {
                    args.push("-run".to_string());
                    args.push(filter.to_string());
                }
            }
        }
        args
    }
}

fn parse_framework(raw: &str) -> Result<Framework> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "cargo" | "rust" => Ok(Framework::Cargo),
        "pytest" | "py" | "python" => Ok(Framework::Pytest),
        "jest" | "js" | "node" => Ok(Framework::Jest),
        "vitest" => Ok(Framework::Vitest),
        "go" | "golang" => Ok(Framework::Go),
        other => bail!("unknown framework '{other}' (use cargo, pytest, jest, vitest, or go)"),
    }
}

/// Inspect the workspace and pick the test framework.
fn detect(base: &Path) -> Result<Framework> {
    if base.join("Cargo.toml").is_file() {
        return Ok(Framework::Cargo);
    }
    if base.join("go.mod").is_file() {
        return Ok(Framework::Go);
    }
    if base.join("package.json").is_file() {
        let manifest = std::fs::read_to_string(base.join("package.json")).unwrap_or_default();
        if manifest.contains("vitest") {
            return Ok(Framework::Vitest);
        }
        if manifest.contains("jest") || manifest.contains("\"test\"") {
            return Ok(Framework::Jest);
        }
        return Ok(Framework::Jest);
    }
    if base.join("pyproject.toml").is_file()
        || base.join("pytest.ini").is_file()
        || base.join("setup.cfg").is_file()
        || base.join("tox.ini").is_file()
        || base.join("tests").is_dir()
    {
        return Ok(Framework::Pytest);
    }
    bail!(
        "could not detect a test framework in {} (expected Cargo.toml, go.mod, package.json, or pytest config); pass framework explicitly",
        base.display()
    )
}

#[derive(Debug, Default, Clone)]
struct Failure {
    name: String,
    location: Option<String>,
    details: Vec<String>,
}

#[derive(Debug, Default, Clone)]
struct Summary {
    passed: Option<usize>,
    failed: Option<usize>,
    skipped: Option<usize>,
    summary_line: Option<String>,
    failures: Vec<Failure>,
}

pub struct TestRunner;

#[async_trait]
impl Tool for TestRunner {
    fn name(&self) -> &'static str {
        "test_runner"
    }

    fn description(&self) -> &'static str {
        "Detect and run the project's test suite (cargo test, pytest, jest, vitest, or go test), \
         then report pass/fail counts and each failure with its location and assertion details. \
         Use framework= to override detection and filter= to run a subset."
    }

    fn schema(&self) -> Value {
        schema_object(
            json!({
                "path": {"type": "string", "description": "Project directory. Defaults to the workspace root."},
                "framework": {
                    "type": "string",
                    "enum": ["cargo", "pytest", "jest", "vitest", "go"],
                    "description": "Override framework detection."
                },
                "filter": {
                    "type": "string",
                    "description": "Only run tests matching this name/filter (cargo/pytest/go: name filter, jest/vitest: -t pattern)."
                },
                "timeout_secs": {
                    "type": "integer",
                    "minimum": 10,
                    "maximum": 1800,
                    "description": "Timeout in seconds. Default 600."
                },
                "max_failures": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 100,
                    "description": "Maximum failures to report in detail. Default 20."
                }
            }),
            &[],
        )
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let base = match optional_str(&args, "path").filter(|path| !path.trim().is_empty()) {
            Some(path) => ctx.resolve(path)?,
            None => ctx.cwd.clone(),
        };
        if !base.is_dir() {
            bail!("{} is not a directory", ctx.display(&base));
        }
        let framework = match optional_str(&args, "framework") {
            Some(raw) => parse_framework(raw)?,
            None => detect(&base)?,
        };
        let filter = optional_str(&args, "filter");
        let timeout = Duration::from_secs(
            optional_u64(&args, "timeout_secs")?
                .unwrap_or(600)
                .clamp(10, 1_800),
        );
        let max_failures = optional_u64(&args, "max_failures")?
            .unwrap_or(20)
            .clamp(1, 100) as usize;

        let program = framework.program();
        let mut command = Command::new(program);
        command.args(framework.args(filter)).current_dir(&base);

        let started = std::time::Instant::now();
        let observer: Option<super::process::OutputObserver> =
            ctx.progress.as_ref().map(|reporter| {
                let reporter = reporter.clone();
                std::sync::Arc::new(move |stream, bytes: &[u8]| {
                    reporter.report(stream, &String::from_utf8_lossy(bytes));
                }) as super::process::OutputObserver
            });
        let output = super::process::run_with_stdin_observed(
            command,
            timeout,
            ctx.max_output_bytes,
            None,
            observer,
        )
        .await
        .with_context(|| format!("cannot run {}", framework.name()))?;
        let raw = format!("{}\n{}", output.stdout, output.stderr);
        let summary = parse_output(framework, &raw);

        let status_line = if output.timed_out {
            format!("timed out after {}s", timeout.as_secs())
        } else if let Some(code) = output.exit_code() {
            format!("exit code {code}")
        } else {
            "terminated by signal".to_string()
        };

        let mut report = String::new();
        report.push_str(&format!("framework: {}\n", framework.name()));
        report.push_str(&format!("cwd: {}\n", ctx.display(&base)));
        report.push_str(&format!("status: {status_line}\n"));
        if let Some(line) = &summary.summary_line {
            report.push_str(&format!("summary: {}\n", line.trim()));
        } else {
            let mut parts = Vec::new();
            if let Some(passed) = summary.passed {
                parts.push(format!("{passed} passed"));
            }
            if let Some(failed) = summary.failed {
                parts.push(format!("{failed} failed"));
            }
            if let Some(skipped) = summary.skipped {
                parts.push(format!("{skipped} skipped"));
            }
            if !parts.is_empty() {
                report.push_str(&format!("summary: {}\n", parts.join("; ")));
            }
        }

        if summary.failures.is_empty() {
            if output.success() {
                report.push_str("all tests passed");
            } else {
                report.push_str("no parseable failures; see raw output below");
            }
            report.push('\n');
        } else {
            report.push_str(&format!("\nfailures ({}):\n", summary.failures.len()));
            for (index, failure) in summary.failures.iter().take(max_failures).enumerate() {
                report.push_str(&format!("  {}. {}", index + 1, failure.name));
                if let Some(location) = &failure.location {
                    report.push_str(&format!("  [{location}]"));
                }
                report.push('\n');
                for detail in failure.details.iter().take(6) {
                    report.push_str(&format!("     {}\n", detail.trim()));
                }
            }
            if summary.failures.len() > max_failures {
                report.push_str(&format!(
                    "  ... ({} more failures not shown)\n",
                    summary.failures.len() - max_failures
                ));
            }
        }

        let tail = tail_lines(&raw, 40);
        if !tail.trim().is_empty() {
            report.push_str("\n--- output tail ---\n");
            report.push_str(&tail);
        }

        let mut result = ToolOutput::text(report);
        result.metadata.exit_code = Some(if output.timed_out {
            -1
        } else {
            output.exit_code().map(i64::from).unwrap_or(-2)
        });
        result.metadata.duration_ms =
            Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        result.metadata.truncated = Some(output.stdout_truncated || output.stderr_truncated);
        Ok(result)
    }
}

fn tail_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(count);
    lines[start..].join("\n")
}

fn parse_output(framework: Framework, raw: &str) -> Summary {
    match framework {
        Framework::Cargo => parse_cargo(raw),
        Framework::Pytest => parse_pytest(raw),
        Framework::Jest => parse_jest(raw),
        Framework::Vitest => parse_jest(raw),
        Framework::Go => parse_go(raw),
    }
}

// ---------------------------------------------------------------------------
// parsers
// ---------------------------------------------------------------------------

/// Find "N <label>" in a summary line, tolerating separators like `;`, `,`, `|`.
fn count_field(line: &str, label: &str) -> Option<usize> {
    let tokens: Vec<&str> = line
        .split(|ch: char| ch.is_whitespace() || ch == ';' || ch == ',' || ch == '|')
        .filter(|token| !token.is_empty())
        .collect();
    for (index, token) in tokens.iter().enumerate() {
        let cleaned = token.trim_matches(|ch: char| !ch.is_ascii_alphabetic());
        if cleaned.eq_ignore_ascii_case(label)
            && let Some(previous) = index.checked_sub(1).and_then(|i| tokens.get(i))
        {
            let digits: String = previous.chars().filter(|ch| ch.is_ascii_digit()).collect();
            if let Ok(value) = digits.parse() {
                return Some(value);
            }
        }
    }
    None
}

fn push_failure(failures: &mut Vec<Failure>, failure: Failure) {
    if let Some(existing) = failures.iter_mut().find(|item| item.name == failure.name) {
        if existing.location.is_none() {
            existing.location = failure.location;
        }
        for detail in failure.details {
            if !existing.details.contains(&detail) {
                existing.details.push(detail);
            }
        }
    } else if !failure.name.is_empty() {
        failures.push(failure);
    }
}

fn parse_cargo(raw: &str) -> Summary {
    let mut summary = Summary::default();
    let mut in_failures_block = false;
    let mut pending: Option<Failure> = None;

    for line in raw.lines() {
        let trimmed = line.trim_end();

        if trimmed.contains("test result:") {
            summary.summary_line = Some(trimmed.trim().to_string());
            summary.passed = count_field(trimmed, "passed");
            summary.failed = count_field(trimmed, "failed");
            summary.skipped = count_field(trimmed, "ignored");
            in_failures_block = false;
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("---- ")
            && let Some(name) = rest.strip_suffix(" stdout ----")
        {
            if let Some(failure) = pending.take() {
                push_failure(&mut summary.failures, failure);
            }
            pending = Some(Failure {
                name: name.trim().to_string(),
                ..Default::default()
            });
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("thread '")
            && let Some((name, after)) = rest.split_once("' panicked at ")
        {
            let failure = pending.get_or_insert_with(|| Failure {
                name: name.to_string(),
                ..Default::default()
            });
            failure.location = Some(after.trim_end_matches(':').trim().to_string());
            continue;
        }

        if trimmed.starts_with("note: run with") || trimmed.starts_with("note: Some tests") {
            if let Some(failure) = pending.take() {
                push_failure(&mut summary.failures, failure);
            }
            continue;
        }

        if trimmed == "failures:" {
            in_failures_block = true;
            continue;
        }
        if in_failures_block {
            if trimmed.is_empty() {
                in_failures_block = false;
            } else if trimmed.starts_with("    ") {
                let name = trimmed.trim().to_string();
                if !name.is_empty() {
                    push_failure(
                        &mut summary.failures,
                        Failure {
                            name,
                            ..Default::default()
                        },
                    );
                }
            }
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("test ")
            && let Some(name) = rest.strip_suffix("... FAILED")
        {
            push_failure(
                &mut summary.failures,
                Failure {
                    name: name.trim().to_string(),
                    ..Default::default()
                },
            );
            continue;
        }

        if let Some(failure) = pending.as_mut()
            && !trimmed.trim().is_empty()
        {
            failure.details.push(trimmed.trim().to_string());
        }
    }
    if let Some(failure) = pending.take() {
        push_failure(&mut summary.failures, failure);
    }
    summary
}

fn parse_pytest(raw: &str) -> Summary {
    let mut summary = Summary::default();
    let mut last_failure: Option<usize> = None;

    for line in raw.lines() {
        let trimmed = line.trim_end();

        if trimmed.starts_with("FAILED ") || trimmed.starts_with("ERROR ") {
            let body = trimmed
                .strip_prefix("FAILED ")
                .or_else(|| trimmed.strip_prefix("ERROR "))
                .unwrap_or(trimmed);
            let (name, message) = match body.split_once(" - ") {
                Some((name, message)) => (name.trim(), message.trim()),
                None => (body.trim(), ""),
            };
            let failure = Failure {
                name: name.to_string(),
                details: if message.is_empty() {
                    Vec::new()
                } else {
                    vec![message.to_string()]
                },
                ..Default::default()
            };
            push_failure(&mut summary.failures, failure);
            last_failure = summary.failures.len().checked_sub(1);
            continue;
        }

        let is_summary = trimmed.contains(" passed")
            || trimmed.contains(" failed")
            || trimmed.contains(" error");
        if is_summary && (trimmed.starts_with('=') || trimmed.starts_with("==")) {
            let cleaned = trimmed.trim_matches(|ch: char| ch == '=' || ch.is_whitespace());
            summary.summary_line = Some(cleaned.to_string());
            summary.passed = count_field(cleaned, "passed");
            summary.failed =
                count_field(cleaned, "failed").or_else(|| count_field(cleaned, "error"));
            summary.skipped = count_field(cleaned, "skipped");
            continue;
        }

        // Assertion detail lines: "E   assert 1 == 2".
        if let Some(rest) = trimmed.trim_start().strip_prefix("E ")
            && let Some(index) = last_failure
            && let Some(failure) = summary.failures.get_mut(index)
        {
            let detail = rest.trim();
            if !detail.is_empty() && failure.details.len() < 6 {
                failure.details.push(detail.to_string());
            }
        }
    }
    summary
}

fn parse_jest(raw: &str) -> Summary {
    let mut summary = Summary::default();
    let mut current_file: Option<String> = None;
    let mut current: Option<Failure> = None;

    for line in raw.lines() {
        let trimmed = line.trim_end();

        if let Some(rest) = trimmed.strip_prefix("FAIL ") {
            current_file = Some(rest.trim().to_string());
            continue;
        }

        let marker = trimmed
            .trim_start()
            .strip_prefix("● ")
            .map(str::trim)
            .or_else(|| trimmed.trim_start().strip_prefix("✕ ").map(str::trim))
            .or_else(|| trimmed.trim_start().strip_prefix("× ").map(str::trim));
        if let Some(name) = marker {
            if let Some(failure) = current.take() {
                push_failure(&mut summary.failures, failure);
            }
            current = Some(Failure {
                name: name.split(" (").next().unwrap_or(name).trim().to_string(),
                location: current_file.clone(),
                ..Default::default()
            });
            continue;
        }

        if let Some(line) = trimmed.strip_prefix("Tests:") {
            summary.summary_line = Some(format!("Tests:{line}").trim().to_string());
            summary.passed = count_field(line, "passed");
            summary.failed = count_field(line, "failed");
            summary.skipped = count_field(line, "skipped");
            continue;
        }

        if let Some(failure) = current.as_mut() {
            let detail = trimmed.trim();
            if (detail.starts_with("Expected:")
                || detail.starts_with("Received:")
                || detail.starts_with("expect(")
                || detail.starts_with(">")
                || detail.starts_with("at "))
                && !detail.is_empty()
                && failure.details.len() < 6
            {
                failure.details.push(detail.to_string());
            }
        }
    }
    if let Some(failure) = current.take() {
        push_failure(&mut summary.failures, failure);
    }
    summary
}

fn parse_go(raw: &str) -> Summary {
    let mut summary = Summary::default();
    let mut current: Option<Failure> = None;
    let mut passed = 0usize;
    let mut failed = 0usize;

    for line in raw.lines() {
        let trimmed = line.trim_end();

        if let Some(rest) = trimmed.strip_prefix("--- PASS: ") {
            passed += 1;
            let _ = rest;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("--- FAIL: ") {
            failed += 1;
            if let Some(failure) = current.take() {
                push_failure(&mut summary.failures, failure);
            }
            let name = rest.split(" (").next().unwrap_or(rest).trim().to_string();
            current = Some(Failure {
                name,
                ..Default::default()
            });
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("--- SKIP: ") {
            let _ = rest;
            continue;
        }

        if let Some(failure) = current.as_mut() {
            let detail = trimmed.trim();
            if detail.is_empty() {
                continue;
            }
            // "file_test.go:12: got 1, want 2"
            if failure.location.is_none()
                && let Some((location, message)) = detail.split_once(": ")
                && location.contains(".go:")
            {
                failure.location = Some(location.to_string());
                if failure.details.len() < 6 {
                    failure.details.push(message.to_string());
                }
                continue;
            }
            if failure.details.len() < 6 {
                failure.details.push(detail.to_string());
            }
        }
    }
    if let Some(failure) = current.take() {
        push_failure(&mut summary.failures, failure);
    }
    if passed > 0 || failed > 0 {
        summary.passed = Some(passed);
        summary.failed = Some(failed);
        summary.summary_line = Some(format!("{passed} passed, {failed} failed"));
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parses_cargo_failures_and_counts() {
        let raw = r#"
running 3 tests
test tests::ok ... ok
test tests::bad ... FAILED

failures:

---- tests::bad stdout ----
thread 'tests::bad' panicked at src/lib.rs:10:5:
expected 2, got 1
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

failures:
    tests::bad

test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
"#;
        let summary = parse_cargo(raw);
        assert_eq!(summary.passed, Some(2));
        assert_eq!(summary.failed, Some(1));
        assert_eq!(summary.failures.len(), 1);
        assert_eq!(summary.failures[0].name, "tests::bad");
        assert_eq!(
            summary.failures[0].location.as_deref(),
            Some("src/lib.rs:10:5")
        );
        assert!(
            summary.failures[0]
                .details
                .iter()
                .any(|detail| detail.contains("expected 2, got 1")),
            "details: {:?}",
            summary.failures[0].details
        );
    }

    #[test]
    fn parses_pytest_failures_and_summary() {
        let raw = r#"
FAILED tests/test_math.py::test_add - AssertionError: assert 1 == 2
E   assert 1 == 2
E    +  where 1 = add(0, 1)
========================= 1 failed, 2 passed in 0.12s =========================
"#;
        let summary = parse_pytest(raw);
        assert_eq!(summary.failed, Some(1));
        assert_eq!(summary.passed, Some(2));
        assert_eq!(summary.failures.len(), 1);
        assert_eq!(summary.failures[0].name, "tests/test_math.py::test_add");
        assert!(
            summary.failures[0]
                .details
                .iter()
                .any(|detail| detail.contains("assert 1 == 2"))
        );
    }

    #[test]
    fn parses_jest_failures() {
        let raw = r#"
FAIL src/sum.test.ts
  ● sum › adds numbers

    expect(received).toBe(expected)

    Expected: 3
    Received: 2

Tests:       1 failed, 2 passed, 3 total
"#;
        let summary = parse_jest(raw);
        assert_eq!(summary.failed, Some(1));
        assert_eq!(summary.passed, Some(2));
        assert_eq!(summary.failures.len(), 1);
        assert_eq!(summary.failures[0].name, "sum › adds numbers");
        assert_eq!(
            summary.failures[0].location.as_deref(),
            Some("src/sum.test.ts")
        );
        assert!(
            summary.failures[0]
                .details
                .iter()
                .any(|d| d.contains("Expected: 3"))
        );
    }

    #[test]
    fn parses_go_failures() {
        let raw = r#"
=== RUN   TestAdd
--- FAIL: TestAdd (0.00s)
    math_test.go:12: got 1, want 2
--- PASS: TestSub (0.00s)
FAIL
FAIL	example.com/math	0.12s
"#;
        let summary = parse_go(raw);
        assert_eq!(summary.passed, Some(1));
        assert_eq!(summary.failed, Some(1));
        assert_eq!(summary.failures.len(), 1);
        assert_eq!(summary.failures[0].name, "TestAdd");
        assert_eq!(
            summary.failures[0].location.as_deref(),
            Some("math_test.go:12")
        );
    }

    #[test]
    fn detects_frameworks_from_project_files() {
        let dir = tempdir().unwrap();
        assert!(detect(dir.path()).is_err());

        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname='x'").unwrap();
        assert_eq!(detect(dir.path()).unwrap(), Framework::Cargo);
        std::fs::remove_file(dir.path().join("Cargo.toml")).unwrap();

        std::fs::write(dir.path().join("go.mod"), "module x").unwrap();
        assert_eq!(detect(dir.path()).unwrap(), Framework::Go);
        std::fs::remove_file(dir.path().join("go.mod")).unwrap();

        std::fs::write(
            dir.path().join("package.json"),
            r#"{"scripts":{"test":"vitest"},"devDependencies":{"vitest":"1"}}"#,
        )
        .unwrap();
        assert_eq!(detect(dir.path()).unwrap(), Framework::Vitest);
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"scripts":{"test":"jest"}}"#,
        )
        .unwrap();
        assert_eq!(detect(dir.path()).unwrap(), Framework::Jest);
        std::fs::remove_file(dir.path().join("package.json")).unwrap();

        std::fs::write(dir.path().join("pyproject.toml"), "[tool.pytest]").unwrap();
        assert_eq!(detect(dir.path()).unwrap(), Framework::Pytest);
    }

    #[test]
    fn framework_args_apply_filters() {
        assert_eq!(
            Framework::Cargo.args(Some("foo")),
            vec!["test", "--color=never", "--", "foo"]
        );
        assert_eq!(
            Framework::Pytest.args(Some("bar")),
            vec!["-q", "--color=no", "-k", "bar"]
        );
        assert_eq!(Framework::Go.args(None), vec!["test", "./..."]);
    }

    #[test]
    fn rejects_unknown_framework() {
        assert!(parse_framework("mocha").is_err());
        assert_eq!(parse_framework("rust").unwrap(), Framework::Cargo);
    }
}
