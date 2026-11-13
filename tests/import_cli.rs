//! End-to-end round trip: import a fixture, list it, and share it back out.

use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::tempdir;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

#[test]
fn cli_import_then_share_round_trips_messages() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("palicode.db");
    let bin = env!("CARGO_BIN_EXE_palicode");

    let imported = Command::new(bin)
        .current_dir(dir.path())
        .env("PALICODE_DB", &db)
        .args([
            "import",
            "--from",
            "claude",
            fixture("claude-session.jsonl").to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        imported.status.success(),
        "import failed: {}",
        String::from_utf8_lossy(&imported.stderr)
    );
    let reports: serde_json::Value = serde_json::from_slice(&imported.stdout).unwrap();
    let id = reports[0]["session"]["id"].as_str().unwrap().to_string();
    assert_eq!(reports[0]["source"], "claude");
    assert!(id.starts_with("imp_"));

    let listed = Command::new(bin)
        .current_dir(dir.path())
        .env("PALICODE_DB", &db)
        .arg("sessions")
        .output()
        .unwrap();
    assert!(listed.status.success());
    assert!(
        String::from_utf8_lossy(&listed.stdout).contains(&id),
        "imported session missing from `sessions`: {}",
        String::from_utf8_lossy(&listed.stdout)
    );

    let shared = Command::new(bin)
        .current_dir(dir.path())
        .env("PALICODE_DB", &db)
        .args(["sessions", "share", &id, "--format", "json"])
        .output()
        .unwrap();
    assert!(
        shared.status.success(),
        "share failed: {}",
        String::from_utf8_lossy(&shared.stderr)
    );
    let shared: serde_json::Value = serde_json::from_slice(&shared.stdout).unwrap();
    assert_eq!(shared["session"]["id"], id);
    assert_eq!(shared["session"]["title"], "Fix the parser");
    let messages = shared["messages"].as_array().unwrap();
    assert!(
        messages.iter().any(|message| {
            message["content"]
                .as_str()
                .is_some_and(|text| text.contains("Please fix the parser"))
        }),
        "original user message missing from shared transcript"
    );
    assert!(
        messages.iter().any(|message| {
            message["content"]
                .as_str()
                .is_some_and(|text| text.contains("The parser is fixed."))
        }),
        "original assistant message missing from shared transcript"
    );
}
