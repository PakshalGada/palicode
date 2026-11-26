# Eval suites

`palicode bench` runs small, reproducible tasks against a pinned model. Each
task is a TOML manifest plus a fixture project; the fixture is copied to a temp
directory, the agent gets the description as a prompt, and the task's command
decides pass/fail.

## Layout

```
bench/suites/smoke/<task-id>/
├── task.toml
└── fixture/
    └── ... project files ...
```

`task.toml`:

```toml
id = "rust-add"
description = "Implement integer addition in `add`. Do not modify the tests."
fixture = "fixture"
command = "cargo test --quiet"
timeout_secs = 180
language = "rust"
```

- `description` is the full prompt sent to the agent.
- `fixture` is relative to the task directory.
- `command` runs in the copied fixture; a zero exit code passes.
- `language` is metadata (`rust`, `js`, `python`, ...).

## Commands

```bash
# Validate every manifest and fixture without a model (CI-safe).
palicode bench --suite smoke --check

# List tasks.
palicode bench --suite smoke --list

# Run a pinned model and print a table.
palicode bench --suite smoke --model qwen3.5:9b

# Run only matching task ids, with JSON output.
palicode bench --suite smoke --filter rust- --json

# Use a suite outside the current checkout.
PALICODE_BENCH_DIR=/path/to/bench/suites palicode bench --suite smoke --model ...
```

The harness uses fresh temp directories, never mutates the fixture, and runs
the agent with `full-auto` approval and automatic verification disabled so the
task's own command remains the single pass/fail gate.

The smoke suite has 20 tasks: 8 Rust (`cargo test`), 6 JavaScript
(`node --test`), and 6 Python (`python3 -m unittest`).
