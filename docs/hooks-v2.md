# Hooks v2

Hooks are command or HTTP endpoints configured under `[[hooks.rules]]`.

```toml
[[hooks.rules]]
event = "PreToolUse"
matcher = "edit_file|write_file"
type = "command"          # command (default) or http
command = "..."
fail_closed = false
timeout_secs = 10

[[hooks.rules]]
event = "PostToolUse"
matcher = "run_shell"
type = "http"
url = "https://hooks.example.com/palicode"
headers = { Authorization = "Bearer $TOKEN" }
fail_closed = true
```

## Events

`SessionStart`, `SessionEnd`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse`,
`PostToolUseFailure`, `PermissionDenied`, `PreCompact`, `PostCompact`, `Stop`,
`StopFailure`, `StopCancelled`, `SubagentStart`, `SubagentStop`,
`WorktreeCreate`, `WorktreeRemove`, `FileChanged`, `PreSkillShellCommand`, and
`Notification`.

## Output

A hook may print JSON:

```json
{
  "decision": "allow|ask|deny",
  "reason": "why",
  "updated_input": {"path": "src/lib.rs"},
  "additional_context": "remember this",
  "replace_output": "redacted result",
  "fail_closed": true
}
```

- `PreToolUse` can deny, ask, or rewrite the tool input.
- `PostToolUse` can replace the model-visible output.
- `UserPromptSubmit` can block or add context.
- `Stop` can request another pass.
- Exit code 2 blocks. Timeouts kill the hook and always block; `fail_closed`
  also blocks transport/HTTP errors.

HTTP hooks receive the same JSON payload as command hooks on the request body.
