//! Phase 0 performance gates.
//!
//! These run in release mode from the CI perf job. Set `PALICODE_PERF=1` to
//! enable them; without it they are skipped so `cargo test` stays fast.

use palicode::config::MathMode;
use palicode::provider::Message;
use palicode::state::StateStore;
use palicode::ui::chat::ChatState;
use palicode::ui::math::MathEngine;
use palicode::ui::theme::{SyntaxEngine, Theme};
use std::hint::black_box;
use std::time::{Duration, Instant};

fn enabled() -> bool {
    std::env::var_os("PALICODE_PERF").is_some()
}

fn budget(name: &str, default_ms: f64) -> Duration {
    let value = std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(default_ms);
    Duration::from_secs_f64(value / 1000.0)
}

fn p95(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    let index = ((samples.len() as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(samples.len() - 1);
    samples[index]
}

#[test]
fn frame_budget_on_a_10k_line_transcript() {
    if !enabled() {
        return;
    }
    let theme = Theme::dark();
    let syntax = SyntaxEngine::new();
    let math = MathEngine::new(MathMode::Unicode);
    let mut chat = ChatState::new();
    for index in 0..10_000 {
        chat.push_info(format!(
            "line {index} with some searchable content and a little length"
        ));
    }
    // Prime the cached transcript; the budget is for steady-state redraws.
    let primed = chat.build_lines(120, &[], &theme, &syntax, &math);
    black_box(primed.len());

    let mut samples = Vec::with_capacity(100);
    for _ in 0..100 {
        let started = Instant::now();
        let lines = chat.build_lines(120, &[], &theme, &syntax, &math);
        let visible = chat.visible_lines(&lines, 40, 2, &theme);
        black_box(visible.len());
        samples.push(started.elapsed());
    }
    let p95 = p95(samples);
    let limit = budget("PALICODE_FRAME_BUDGET_MS", 8.0);
    assert!(
        p95 <= limit,
        "frame p95 {:?} exceeds budget {:?} (10k-line transcript)",
        p95,
        limit
    );
}

#[test]
fn visible_slice_cost_is_bounded_by_the_viewport() {
    if !enabled() {
        return;
    }
    let theme = Theme::dark();
    let syntax = SyntaxEngine::new();
    let math = MathEngine::new(MathMode::Unicode);
    let mut chat = ChatState::new();
    for index in 0..100_000 {
        chat.push_info(format!("line {index}"));
    }
    let lines = chat.build_lines(120, &[], &theme, &syntax, &math);
    let started = Instant::now();
    for _ in 0..1_000 {
        black_box(chat.visible_lines(black_box(&lines), 40, 2, black_box(&theme)));
    }
    let per_frame = started.elapsed() / 1_000;
    assert!(
        per_frame < Duration::from_micros(500),
        "visible slice took {:?} per frame for 100k lines",
        per_frame
    );
}

#[test]
fn search_budget_on_100k_messages() {
    if !enabled() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = StateStore::open_at(&dir.path().join("search.db")).unwrap();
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
    let messages: Vec<Message> = (0..100_000)
        .map(|index| {
            Message::user(format!(
                "message {index}: the quick brown fox jumps over the lazy dog"
            ))
        })
        .collect();
    store.append_messages("bench", 0, &messages).unwrap();

    let mut samples = Vec::with_capacity(20);
    for _ in 0..20 {
        let started = Instant::now();
        let hits = store.search_messages("/", "quick brown", 50).unwrap();
        black_box(hits.len());
        samples.push(started.elapsed());
    }
    let median = {
        samples.sort();
        samples[samples.len() / 2]
    };
    let limit = budget("PALICODE_SEARCH_BUDGET_MS", 50.0);
    assert!(
        median <= limit,
        "search median {:?} exceeds budget {:?} at 100k messages",
        median,
        limit
    );
}
