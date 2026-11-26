//! Criterion benchmarks for the hot paths called out in Phase 0.
//!
//! Run all of them with `cargo bench --bench perf`, or one with
//! `cargo bench --bench perf -- markdown`.

use criterion::{Criterion, black_box, criterion_group, criterion_main};
use palicode::config::MathMode;
use palicode::provider::Message;
use palicode::state::StateStore;
use palicode::token::estimate_tokens;
use palicode::tools::edit_match;
use palicode::ui::chat::ChatState;
use palicode::ui::diff::DiffPane;
use palicode::ui::markdown::render_markdown;
use palicode::ui::math::MathEngine;
use palicode::ui::theme::{SyntaxEngine, Theme};

fn markdown_bench(c: &mut Criterion) {
    let theme = Theme::dark();
    let syntax = SyntaxEngine::new();
    let math = MathEngine::new(MathMode::Unicode);
    let text = (0..40)
        .map(|index| {
            format!(
                "## Section {index}\n\nSome **bold** and `code` with a [link](https://example.com).\n\n```rust\nfn main() {{ println!(\"{index}\"); }}\n```\n\n- one\n- two\n- three\n"
            )
        })
        .collect::<String>();
    c.bench_function("markdown_render_40_sections", |b| {
        b.iter(|| {
            black_box(render_markdown(
                black_box(&text),
                100,
                &theme,
                &syntax,
                &math,
                true,
            ))
        })
    });
}

fn chat_bench(c: &mut Criterion) {
    let theme = Theme::dark();
    let syntax = SyntaxEngine::new();
    let math = MathEngine::new(MathMode::Unicode);
    let mut chat = ChatState::new();
    for index in 0..10_000 {
        chat.push_info(format!("line {index} with some searchable content"));
    }
    let first = chat.build_lines(100, &[], &theme, &syntax, &math);
    black_box(first.len());
    c.bench_function("chat_build_cached_10k", |b| {
        b.iter(|| black_box(chat.build_lines(100, &[], &theme, &syntax, &math).len()))
    });
}

fn edit_match_bench(c: &mut Criterion) {
    let haystack = (0..200)
        .map(|index| format!("fn function_{index}() {{\n    let value = {index};\n}}\n"))
        .collect::<String>();
    let old = "fn function_120() {\n    let value = 120;\n}";
    let new = "fn function_120() {\n    let value = 121;\n}";
    c.bench_function("edit_match_exact", |b| {
        b.iter(|| black_box(edit_match::apply(&haystack, old, new, false).map(|a| a.occurrences)))
    });
    c.bench_function("edit_match_folded", |b| {
        let drifted = old.replace('=', "＝");
        b.iter(|| {
            black_box(edit_match::apply(&haystack, &drifted, new, false).map(|a| a.occurrences))
        })
    });
}

fn token_bench(c: &mut Criterion) {
    let text = "The quick brown fox jumps over the lazy dog. ".repeat(1_000);
    c.bench_function("token_estimate_45k", |b| {
        b.iter(|| black_box(estimate_tokens(black_box(&text))))
    });
}

fn state_bench(c: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    let store = StateStore::open_at(&dir.path().join("bench.db")).unwrap();
    // Match the CheckpointWriter's intermediate durability level.
    store.set_synchronous("NORMAL").unwrap();
    store
        .insert_session(&palicode::state::SessionRecord {
            id: "bench".to_string(),
            title: "bench".to_string(),
            provider: String::new(),
            model: String::new(),
            cwd: "/".to_string(),
            status: "idle".to_string(),
            turns: 0,
            created_at: 0,
            updated_at: 0,
        })
        .unwrap();
    let messages: Vec<Message> = (0..2_000)
        .map(|index| Message::user(format!("message {index} with enough words to be realistic")))
        .collect();
    store.append_messages("bench", 0, &messages).unwrap();
    c.bench_function("state_append_tail_2k", |b| {
        b.iter(|| {
            store
                .append_messages("bench", 1_990, &messages[1_990..])
                .unwrap();
            black_box(())
        })
    });
    c.bench_function("state_load_2k", |b| {
        b.iter(|| black_box(store.load_messages("bench").unwrap().len()))
    });
    c.bench_function("state_search_fts", |b| {
        b.iter(|| black_box(store.search_messages("/", "message", 50).unwrap().len()))
    });
}

fn diff_bench(c: &mut Criterion) {
    let theme = Theme::dark();
    let syntax = SyntaxEngine::new();
    let patch = (0..200)
        .map(|index| {
            format!(
                "--- a/src/file_{index}.rs\n+++ b/src/file_{index}.rs\n@@ -1,3 +1,3 @@\n fn main() {{\n-    let value = {index};\n+    let value = {};\n }}\n",
                index + 1
            )
        })
        .collect::<String>();
    let mut pane = DiffPane::new();
    pane.ingest("apply_patch", &patch).unwrap();
    c.bench_function("diff_build_200_files", |b| {
        b.iter(|| black_box(pane.build_lines(120, &theme, &syntax).len()))
    });
}

criterion_group!(
    hot_paths,
    markdown_bench,
    chat_bench,
    edit_match_bench,
    token_bench,
    state_bench,
    diff_bench
);
criterion_main!(hot_paths);
