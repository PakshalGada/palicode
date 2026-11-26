# Performance baseline

Phase 0 establishes the numbers the rest of the roadmap is measured against.
Re-measure before and after any change to the render, provider, or state paths.

## How to measure

```bash
# Release build first: the gates are meaningless in debug mode.
cargo build --release

# Cold/warm first paint, hydration, and frame budget on a 10k-line transcript.
scripts/bench-startup.sh target/release/palicode 5

# Hard budgets (exit non-zero on regression).
scripts/perf-gate.sh target/release/palicode

# Hot-path microbenchmarks.
cargo bench --bench perf

# End-to-end phase timings for a real session.
PALICODE_TRACE=1 target/release/palicode
```

The in-app performance HUD is bound to **F12** and shows frame p95, transcript
line count, transcript cache hit rate, database time, and provider time.

## Baseline — 2026-11-26

Machine: 16-core Intel i5-13450HX, Linux x86_64, release profile
(`lto = "fat"`, `codegen-units = 1`, `strip = "symbols"`, `panic = "abort"`).

| Metric | Budget | Observed |
|---|---|---|
| Stripped binary | < 20 MB | 18 MB |
| First paint (cold) | < 50 ms | 21.6 ms |
| First paint (warm) | < 50 ms | 18.5 ms |
| Local hydration (fresh DB, includes FTS build) | < 300 ms | 138.6 ms |
| Local hydration (warm) | < 300 ms | 15.2 ms |
| Frame p95, 10k-line transcript | < 8 ms | 2.0 ms |
| Incremental checkpoint (10-message tail, `synchronous=NORMAL`) | < 2 ms | 0.37–0.51 ms |
| Search at 100k messages | < 50 ms | gated by `cargo test --release --test perf_gate` |

Criterion medians (`cargo bench --bench perf`):

| Benchmark | Median |
|---|---|
| `markdown_render_40_sections` | 227 µs |
| `chat_build_cached_10k` | 17.8 ns |
| `edit_match_exact` | 3.25 µs |
| `edit_match_folded` | 1.68 ms |
| `token_estimate_45k` | 1.76 µs |
| `state_append_tail_2k` | 0.43 ms |
| `state_load_2k` | 0.50 ms |
| `state_search_fts` | 0.24 ms |
| `diff_build_200_files` (cached) | 57 ns |

## Repo map

`palicode-index` is a separate binary, so these numbers do not include the main
binary's size or startup time.

| Metric | Budget | Observed |
|---|---|---|
| 106-file Rust/TS/Python tree, cold | — | 888 ms |
| Same tree, warm (all files reused) | < 200 ms | 29 ms |
| 530-file copy, cold | < 2 s | measured by `scripts/perf-gate.sh` in CI |
| Rendered prompt section | ≤ 2k tokens | capped by `palicode-context::render` |
| Main binary after adding cache types | unchanged | 18 MB |

Notes:

- The first-ever hydration pays for creating the FTS5 index and triggers. That
  is a one-time migration; subsequent starts take the warm path.
- Intermediate checkpoints use `synchronous=NORMAL`; turn ends upgrade to
  `FULL`, so `kill -9` can only lose the in-flight write.
- The transcript cache is stored as `Arc<Vec<Line>>`; each frame clones only the
  visible slice plus two rows of overscan. Streaming redraws are capped at
  30 fps while input echo stays at 60 fps.
- Search ranks a bounded window (200–2,000) of the most recent FTS matches.
  Ordering by bm25 across every match would sort the entire corpus for a common
  term; the recent window keeps a 100k-message search well under budget.

## CI gates

The `perf` job in `.github/workflows/ci.yml` runs the budgets above, the
release-mode render gate (`PALICODE_PERF=1 cargo test --release --test
perf_gate`), and a short criterion smoke run. A regression fails the job.
