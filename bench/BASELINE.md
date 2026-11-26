# Smoke-suite baselines

Baselines are recorded with a pinned model. Re-run after changing the harness,
profiles, tool repair, or prompts.

```bash
palicode bench --suite smoke --model <model-id> --json > baseline.json
```

## 2026-11-26

Machine: 16-core Intel i5-13450HX, Linux x86_64. Harness: `palicode bench
--suite smoke` with a fresh temp directory per task.

### Local

Model: `ollama/richardyoung/mythos-qwen-1.5b-abliterated:latest` (profile
`local`, 10 tools).

Sampled run (the full 20-task run takes a few minutes on this model):

| Task | Result | Time | Tool calls |
|---|---|---|---|
| `js-add` | fail | 17.6 s | 0 |
| `py-add` | fail | 21.1 s | 1 |

The model returned prose without editing the fixture in `js-add`, and made one
tool call in `py-add`. This is the expected kind of failure the parity work
(profiles, repair, recovery, repo map) is meant to reduce; re-record after the
next parity change to compare.

### Frontier

Not recorded in this environment (requires provider credentials). Run the
command above with a frontier model and append the table:

| Model | Passed | Notes |
|---|---|---|
| _(pending)_ | | |

The harness itself is validated by `palicode bench --suite smoke --check` in CI
and by the reference implementations used when the suite was authored (all 20
fixtures pass once solved).
