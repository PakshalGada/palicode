//! Lightweight, always-available performance instrumentation.
//!
//! `PALICODE_TRACE=1` turns on phase logging: startup marks are printed to
//! stderr (or appended to `$PALICODE_TRACE_FILE`), and every annotation is
//! included in the end-of-run report. The counters are cheap enough to leave
//! on permanently, which is what powers the in-app performance HUD (F12).
//!
//! Nothing here makes a network call or writes to the repository.

use std::io::Write;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

static ENABLED: AtomicBool = AtomicBool::new(false);
static START: OnceLock<Instant> = OnceLock::new();

static DB_LAST_US: AtomicU64 = AtomicU64::new(0);
static DB_TOTAL_US: AtomicU64 = AtomicU64::new(0);
static DB_COUNT: AtomicU64 = AtomicU64::new(0);
static DB_MAX_US: AtomicU64 = AtomicU64::new(0);

static PROVIDER_LAST_US: AtomicU64 = AtomicU64::new(0);
static PROVIDER_TOTAL_US: AtomicU64 = AtomicU64::new(0);
static PROVIDER_COUNT: AtomicU64 = AtomicU64::new(0);
static PROVIDER_MAX_US: AtomicU64 = AtomicU64::new(0);
static PROVIDER_FIRST_TOKEN_US: AtomicU64 = AtomicU64::new(0);

static FRAME_LAST_US: AtomicU64 = AtomicU64::new(0);
static FRAME_TOTAL_US: AtomicU64 = AtomicU64::new(0);
static FRAME_COUNT: AtomicU64 = AtomicU64::new(0);
static FRAME_MAX_US: AtomicU64 = AtomicU64::new(0);

static TRANSCRIPT_LINES: AtomicU64 = AtomicU64::new(0);
static CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static CACHE_MISSES: AtomicU64 = AtomicU64::new(0);

const FRAME_SAMPLES: usize = 256;

static FRAME_HISTORY: Mutex<Vec<u64>> = Mutex::new(Vec::new());
static STARTUP_MARKS: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());

/// Initialise tracing. Safe to call more than once; the first call wins.
pub fn init() {
    let _ = START.set(Instant::now());
    if std::env::var_os("PALICODE_TRACE").is_some_and(|value| {
        !matches!(
            value.to_string_lossy().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "none" | ""
        )
    }) {
        ENABLED.store(true, Ordering::Relaxed);
    }
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

fn start() -> Instant {
    *START.get_or_init(Instant::now)
}

fn emit(line: &str) {
    if !enabled() {
        return;
    }
    if let Some(path) = std::env::var_os("PALICODE_TRACE_FILE") {
        let path = std::path::PathBuf::from(path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(file, "{line}");
            return;
        }
    }
    eprintln!("{line}");
}

/// Microseconds since process start.
pub fn elapsed_us() -> u64 {
    start().elapsed().as_micros().min(u64::MAX as u128) as u64
}

/// Record a named startup phase. Cheap no-op unless tracing is enabled.
pub fn mark(name: &str) {
    let at = elapsed_us();
    if let Ok(mut marks) = STARTUP_MARKS.lock() {
        marks.push((name.to_string(), at));
    }
    emit(&format!("trace {name:>28} +{:>8.2}ms", at as f64 / 1000.0));
}

/// A timed scope. The timer only starts when tracing or the HUD needs it.
pub struct Timing {
    kind: Kind,
    start: Option<Instant>,
}

#[derive(Clone, Copy)]
enum Kind {
    Db,
    Provider,
    Frame,
}

impl Timing {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            start: Some(Instant::now()),
        }
    }

    pub fn elapsed_us(&self) -> u64 {
        self.start
            .map(|start| start.elapsed().as_micros().min(u64::MAX as u128) as u64)
            .unwrap_or(0)
    }
}

impl Drop for Timing {
    fn drop(&mut self) {
        let us = self.elapsed_us();
        match self.kind {
            Kind::Db => record_db_us(us),
            Kind::Provider => record_provider_us(us),
            Kind::Frame => record_frame_us(us),
        }
    }
}

pub fn db() -> Timing {
    Timing::new(Kind::Db)
}

pub fn provider() -> Timing {
    Timing::new(Kind::Provider)
}

pub fn frame() -> Timing {
    Timing::new(Kind::Frame)
}

fn bump(last: &AtomicU64, total: &AtomicU64, count: &AtomicU64, max: &AtomicU64, us: u64) {
    last.store(us, Ordering::Relaxed);
    total.fetch_add(us, Ordering::Relaxed);
    count.fetch_add(1, Ordering::Relaxed);
    max.fetch_max(us, Ordering::Relaxed);
}

pub fn record_db_us(us: u64) {
    bump(&DB_LAST_US, &DB_TOTAL_US, &DB_COUNT, &DB_MAX_US, us);
}

pub fn record_provider_us(us: u64) {
    bump(
        &PROVIDER_LAST_US,
        &PROVIDER_TOTAL_US,
        &PROVIDER_COUNT,
        &PROVIDER_MAX_US,
        us,
    );
}

pub fn record_first_token_us(us: u64) {
    PROVIDER_FIRST_TOKEN_US.store(us, Ordering::Relaxed);
}

pub fn record_frame_us(us: u64) {
    bump(
        &FRAME_LAST_US,
        &FRAME_TOTAL_US,
        &FRAME_COUNT,
        &FRAME_MAX_US,
        us,
    );
    if let Ok(mut history) = FRAME_HISTORY.lock() {
        if history.len() >= FRAME_SAMPLES {
            history.remove(0);
        }
        history.push(us);
    }
}

pub fn record_transcript_lines(lines: usize) {
    TRANSCRIPT_LINES.store(lines as u64, Ordering::Relaxed);
}

pub fn record_cache(hit: bool) {
    if hit {
        CACHE_HITS.fetch_add(1, Ordering::Relaxed);
    } else {
        CACHE_MISSES.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub elapsed_ms: f64,
    pub frame_last_ms: f64,
    pub frame_p95_ms: f64,
    pub frame_max_ms: f64,
    pub frame_count: u64,
    pub db_last_ms: f64,
    pub db_total_ms: f64,
    pub db_count: u64,
    pub db_max_ms: f64,
    pub provider_last_ms: f64,
    pub provider_total_ms: f64,
    pub provider_count: u64,
    pub provider_first_token_ms: f64,
    pub transcript_lines: u64,
    pub cache_hit_rate: f64,
    pub startup: Vec<(String, f64)>,
}

impl Snapshot {
    pub fn cache_hit_rate_percent(&self) -> f64 {
        self.cache_hit_rate * 100.0
    }
}

fn ms(us: u64) -> f64 {
    us as f64 / 1000.0
}

pub fn snapshot() -> Snapshot {
    let frame_p95_us = {
        let history = FRAME_HISTORY
            .lock()
            .map(|history| history.clone())
            .unwrap_or_default();
        if history.is_empty() {
            0
        } else {
            let mut sorted = history;
            sorted.sort_unstable();
            let index = ((sorted.len() as f64 * 0.95).ceil() as usize)
                .saturating_sub(1)
                .min(sorted.len() - 1);
            sorted[index]
        }
    };
    let hits = CACHE_HITS.load(Ordering::Relaxed);
    let misses = CACHE_MISSES.load(Ordering::Relaxed);
    let total = hits + misses;
    Snapshot {
        elapsed_ms: ms(elapsed_us()),
        frame_last_ms: ms(FRAME_LAST_US.load(Ordering::Relaxed)),
        frame_p95_ms: ms(frame_p95_us),
        frame_max_ms: ms(FRAME_MAX_US.load(Ordering::Relaxed)),
        frame_count: FRAME_COUNT.load(Ordering::Relaxed),
        db_last_ms: ms(DB_LAST_US.load(Ordering::Relaxed)),
        db_total_ms: ms(DB_TOTAL_US.load(Ordering::Relaxed)),
        db_count: DB_COUNT.load(Ordering::Relaxed),
        db_max_ms: ms(DB_MAX_US.load(Ordering::Relaxed)),
        provider_last_ms: ms(PROVIDER_LAST_US.load(Ordering::Relaxed)),
        provider_total_ms: ms(PROVIDER_TOTAL_US.load(Ordering::Relaxed)),
        provider_count: PROVIDER_COUNT.load(Ordering::Relaxed),
        provider_first_token_ms: ms(PROVIDER_FIRST_TOKEN_US.load(Ordering::Relaxed)),
        transcript_lines: TRANSCRIPT_LINES.load(Ordering::Relaxed),
        cache_hit_rate: if total == 0 {
            0.0
        } else {
            hits as f64 / total as f64
        },
        startup: STARTUP_MARKS
            .lock()
            .map(|marks| {
                marks
                    .iter()
                    .map(|(name, us)| (name.clone(), ms(*us)))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Print a compact end-of-run report. No-op unless tracing is enabled.
pub fn report() {
    if !enabled() {
        return;
    }
    let snapshot = snapshot();
    emit(&format!("trace elapsed {:.2}ms", snapshot.elapsed_ms));
    if snapshot.frame_count > 0 {
        emit(&format!(
            "trace frames count={} last={:.2}ms p95={:.2}ms max={:.2}ms",
            snapshot.frame_count,
            snapshot.frame_last_ms,
            snapshot.frame_p95_ms,
            snapshot.frame_max_ms
        ));
    }
    if snapshot.db_count > 0 {
        emit(&format!(
            "trace db count={} last={:.2}ms avg={:.2}ms max={:.2}ms",
            snapshot.db_count,
            snapshot.db_last_ms,
            snapshot.db_total_ms / snapshot.db_count as f64,
            snapshot.db_max_ms
        ));
    }
    if snapshot.provider_count > 0 {
        emit(&format!(
            "trace provider requests={} last={:.2}ms avg={:.2}ms",
            snapshot.provider_count,
            snapshot.provider_last_ms,
            snapshot.provider_total_ms / snapshot.provider_count as f64
        ));
    }
    emit(&format!(
        "trace transcript lines={} cache_hit={:.0}%",
        snapshot.transcript_lines,
        snapshot.cache_hit_rate_percent()
    ));
}

/// Time a closure, returning its value. Only meaningful for tests/benches.
pub fn measure<T>(closure: impl FnOnce() -> T) -> (T, Duration) {
    let started = Instant::now();
    let value = closure();
    (value, started.elapsed())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_accumulates_counters() {
        record_db_us(1_500);
        record_db_us(500);
        record_frame_us(4_000);
        record_transcript_lines(42);
        record_cache(true);
        record_cache(false);
        let snapshot = snapshot();
        assert!(snapshot.db_count >= 2);
        assert!(snapshot.db_total_ms >= 2.0);
        assert!(snapshot.frame_count >= 1);
        assert!(snapshot.frame_p95_ms >= 4.0);
        assert_eq!(snapshot.transcript_lines, 42);
        assert!((0.0..=1.0).contains(&snapshot.cache_hit_rate));
    }

    #[test]
    fn marks_are_recorded() {
        mark("test:phase");
        let snapshot = snapshot();
        assert!(
            snapshot
                .startup
                .iter()
                .any(|(name, _)| name == "test:phase")
        );
    }
}
