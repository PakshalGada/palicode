//! `palicode perf` — headless startup and render measurements.
//!
//! The command exercises the same bootstrap, transcript cache, and draw path
//! as the TUI, but renders into an in-memory backend so it can run in CI
//! without a terminal or a provider.

use crate::config::Config;
use crate::state::StateStore;
use crate::tools::ToolContext;
use crate::ui::app::App;
use crate::ui::chat::ChatState;
use anyhow::{Context, Result};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde::Serialize;
use std::path::PathBuf;
use std::time::Instant;
use tokio::sync::mpsc;

#[derive(Debug, Serialize)]
struct PerfReport {
    first_paint_ms: f64,
    hydration_ms: f64,
    frame_p50_ms: f64,
    frame_p95_ms: f64,
    frame_max_ms: f64,
    frames: usize,
    transcript_lines: usize,
}

pub fn run(
    config: &Config,
    config_path: PathBuf,
    ctx: ToolContext,
    lines: usize,
    frames: usize,
    json: bool,
) -> Result<()> {
    let started = Instant::now();
    crate::trace::mark("perf:open_state");
    let store = StateStore::open().ok();
    let mut bootstrap = crate::ui::build_bootstrap(store.as_ref(), None, &ctx, "perf", "perf")?;
    crate::trace::mark("perf:hydrated");
    if lines > 0 {
        let mut chat = ChatState::new();
        for index in 0..lines {
            chat.push_info(format!(
                "synthetic transcript line {index}: the quick brown fox jumps over the lazy dog"
            ));
        }
        bootstrap.chat = chat;
        bootstrap.tools = Vec::new();
    }
    let hydration = started.elapsed();

    let (agent_tx, _agent_rx) = mpsc::unbounded_channel();
    let (_ui_tx, ui_rx) = mpsc::unbounded_channel();
    let mut app = App::new(
        config.clone(),
        config_path,
        ctx,
        "perf".to_string(),
        "perf".to_string(),
        store,
        bootstrap,
        agent_tx,
        ui_rx,
    );

    let mut terminal =
        Terminal::new(TestBackend::new(120, 40)).context("cannot create test terminal")?;
    let paint_started = Instant::now();
    terminal
        .draw(|frame| app.draw(frame))
        .context("first paint failed")?;
    let first_paint = paint_started.elapsed();
    crate::trace::mark("perf:first_paint");

    let mut samples = Vec::with_capacity(frames.max(1));
    for _ in 0..frames.max(1) {
        let frame_started = Instant::now();
        terminal
            .draw(|frame| app.draw(frame))
            .context("frame render failed")?;
        samples.push(frame_started.elapsed().as_secs_f64() * 1000.0);
    }
    samples.sort_by(|left, right| left.total_cmp(right));
    let p50 = percentile(&samples, 0.50);
    let p95 = percentile(&samples, 0.95);
    let max = samples.last().copied().unwrap_or(0.0);
    let report = PerfReport {
        first_paint_ms: millis(first_paint),
        hydration_ms: millis(hydration),
        frame_p50_ms: p50,
        frame_p95_ms: p95,
        frame_max_ms: max,
        frames: samples.len(),
        transcript_lines: lines,
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("first paint: {:.2} ms", report.first_paint_ms);
        println!("hydration:   {:.2} ms", report.hydration_ms);
        println!(
            "frame:       p50 {:.2} ms · p95 {:.2} ms · max {:.2} ms ({} frames, {} lines)",
            report.frame_p50_ms,
            report.frame_p95_ms,
            report.frame_max_ms,
            report.frames,
            report.transcript_lines
        );
    }
    Ok(())
}

fn millis(duration: std::time::Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn percentile(samples: &[f64], percentile: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let index = ((samples.len() as f64 * percentile).ceil() as usize)
        .saturating_sub(1)
        .min(samples.len() - 1);
    samples[index]
}
