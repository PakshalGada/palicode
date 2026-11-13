//! Fixture coverage for importing Claude, Codex, and OpenCode sessions.

use palicode::import::{ImportOptions, ImportSource, import_into};
use palicode::provider::types::Role;
use palicode::state::StateStore;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn options(cwd: &Path) -> ImportOptions {
    ImportOptions {
        title: None,
        session: None,
        cwd: cwd.to_path_buf(),
    }
}

#[test]
fn imports_claude_jsonl_and_preserves_tool_round_trip() {
    let dir = tempdir().unwrap();
    let store = StateStore::open_at(&dir.path().join("palicode.db")).unwrap();
    let reports = import_into(
        &store,
        ImportSource::Claude,
        &fixture("claude-session.jsonl"),
        &options(dir.path()),
    )
    .unwrap();
    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert_eq!(report.source, "claude");
    assert_eq!(report.session.title, "Fix the parser");
    assert_eq!(report.session.provider, "anthropic");
    assert_eq!(report.session.model, "claude-sonnet-4-5");
    assert_eq!(report.session.turns, 1);
    assert_eq!(report.session.cwd, dir.path().display().to_string());

    let messages = store.load_messages(&report.session.id).unwrap();
    assert_eq!(messages[0].role, Role::System);
    assert_eq!(messages[1].role, Role::User);
    assert_eq!(messages[2].role, Role::Assistant);
    assert_eq!(messages[2].tool_calls[0].name, "read_file");
    assert_eq!(messages[3].role, Role::Tool);
    assert_eq!(messages[3].tool_call_id.as_deref(), Some("tool-1"));
    assert_eq!(
        messages[3].content.as_deref(),
        Some("fn parse() { todo!() }")
    );
    assert!(
        messages
            .iter()
            .any(|message| message.content.as_deref() == Some("The parser is fixed."))
    );

    let listed = store
        .list_sessions_for_cwd(&dir.path().display().to_string())
        .unwrap();
    assert!(listed.iter().any(|session| session.id == report.session.id));
}

#[test]
fn imports_codex_jsonl_with_function_calls() {
    let dir = tempdir().unwrap();
    let store = StateStore::open_at(&dir.path().join("palicode.db")).unwrap();
    let reports = import_into(
        &store,
        ImportSource::Codex,
        &fixture("codex-session.jsonl"),
        &options(dir.path()),
    )
    .unwrap();
    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert_eq!(report.source, "codex");
    assert_eq!(report.session.provider, "openai");
    assert_eq!(report.session.model, "gpt-5.2");
    assert_eq!(report.session.turns, 1);

    let messages = store.load_messages(&report.session.id).unwrap();
    assert_eq!(messages[0].role, Role::System);
    assert_eq!(messages[1].role, Role::User);
    assert!(
        messages
            .iter()
            .any(|message| message.content.as_deref() == Some("It parses tokens."))
    );
    let call = messages
        .iter()
        .find(|message| message.role == Role::Assistant && !message.tool_calls.is_empty())
        .expect("function call");
    assert_eq!(call.tool_calls[0].id, "call-1");
    assert_eq!(call.tool_calls[0].name, "read_file");
    assert_eq!(
        messages
            .iter()
            .find(|message| message.role == Role::Tool)
            .and_then(|message| message.content.as_deref()),
        Some("fn parse() { todo!() }")
    );
}

#[test]
fn imports_opencode_v2_sqlite() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("opencode.db");
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection
        .execute_batch(
            r#"
            CREATE TABLE session_v2 (
                id TEXT PRIMARY KEY,
                title TEXT,
                directory TEXT,
                model TEXT,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL
            );
            CREATE TABLE session_message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                type TEXT NOT NULL,
                seq INTEGER NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                data TEXT NOT NULL
            );
            "#,
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO session_v2 (id,title,directory,model,time_created,time_updated)
             VALUES (?1,?2,?3,?4,1,2)",
            rusqlite::params![
                "ses_fixture",
                "OpenCode fixture",
                dir.path().display().to_string(),
                r#"{"id":"deepseek-v4-flash","providerID":"opencode-go"}"#
            ],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO session_message (id,session_id,type,seq,time_created,time_updated,data)
             VALUES ('m1','ses_fixture','user',1,1,1,?1)",
            rusqlite::params![r#"{"text":"Hi"}"#],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO session_message (id,session_id,type,seq,time_created,time_updated,data)
             VALUES ('m2','ses_fixture','assistant',2,2,2,?1)",
            rusqlite::params![
                r#"{"content":[{"type":"text","text":"Hello"},{"type":"tool","id":"call-1","name":"read","state":{"status":"completed","input":{"path":"a"},"content":[{"type":"text","text":"file body"}]}}]}"#
            ],
        )
        .unwrap();
    drop(connection);

    let store = StateStore::open_at(&dir.path().join("palicode.db")).unwrap();
    let reports = import_into(&store, ImportSource::Opencode, &db, &options(dir.path())).unwrap();
    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert_eq!(report.session.title, "OpenCode fixture");
    assert_eq!(report.session.provider, "opencode-go");
    assert_eq!(report.session.model, "deepseek-v4-flash");

    let messages = store.load_messages(&report.session.id).unwrap();
    assert!(
        messages
            .iter()
            .any(|message| message.content.as_deref() == Some("Hello"))
    );
    assert!(messages.iter().any(
        |message| message.role == Role::Tool && message.content.as_deref() == Some("file body")
    ));
}
