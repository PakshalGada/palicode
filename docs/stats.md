# Usage statistics

`palicode stats` reads local SQLite only. No network calls are made.

```bash
palicode stats
palicode stats --days 30
palicode stats --all --full
palicode stats --models --tools --cost
palicode stats --json
```

## Recorded data

- `usage_events`: session, turn, kind (`turn`, `compaction`, `critic`, `final`),
  provider, model, input/output/cache tokens, cost, duration, tool calls.
- `tool_events`: tool, duration, success, error class, output bytes.
- `permission_events`: tool, subject, decision, source, mode.
- `plan_events`: submitted, approved, changes requested, revision.

## Status line

`output.status_line_command` receives a JSON payload on stdin:

```json
{
  "cwd": "/work/repo",
  "session_id": "...",
  "mode": "auto-edit",
  "plan_state": "inactive",
  "agent": "build",
  "model": { "id": "gpt-5.1", "display_name": "gpt-5.1" },
  "workspace": { "branch": "main", "repo_root": "/work/repo", "worktree": "/work/repo" },
  "cost": { "total_cost_usd": 0.42, "total_duration_ms": 12345 },
  "context_window": {
    "context_window_size": 128000,
    "context_tokens": 42000,
    "used_percentage": 33,
    "session_usage": {
      "input_tokens": 0, "output_tokens": 0,
      "cache_read_tokens": 0, "cache_write_tokens": 0
    }
  },
  "turn": { "started_at_ms": 0, "elapsed_ms": 0 },
  "agents": { "running": 0, "total": 0 },
  "trigger": "state"
}
```

Without a command, `output.status_line_segments` renders built-in segments:
`mode`, `model`, `cwd`, `git`, `context`, `cost`, `agents`, `plan`, `turn`.
