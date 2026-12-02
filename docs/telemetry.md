# OpenTelemetry

OTLP/HTTP JSON export is opt-in and off by default.

```toml
[telemetry]
enabled = true
endpoint = "http://localhost:4318"
service_name = "palicode"
log_user_prompts = false
log_tool_details = false
log_tool_content = false
```

Or enable with environment variables:

```bash
PALICODE_OTEL=1
OTEL_EXPORTER_OTLP_ENDPOINT=http://collector:4318
OTEL_SERVICE_NAME=palicode
OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer ..."
```

## Signals

Metrics (`/v1/metrics`):

- `palicode.tokens.input`, `output`, `cache_read`, `cache_write`
- `palicode.cost.usd`
- `palicode.turn.duration`
- `palicode.tool.calls`, `palicode.tool.duration`
- `palicode.permission.decisions`

Logs (`/v1/logs`): `session.start`, `turn.start`, `tool.failed`, `tool.result`.

Attributes include `session.id`, `model`, `provider`, `agent`, `turn`, `tool`,
`decision`, `source`, `mode`, and `error.class`.

## Content gates

All content is off by default:

- `log_user_prompts` adds a truncated `user.prompt` attribute to `turn.start`.
- `log_tool_details` adds a truncated `error.detail` to `tool.failed`.
- `log_tool_content` emits `tool.result` with truncated output.

Environment equivalents: `PALICODE_OTEL_LOG_USER_PROMPTS`,
`PALICODE_OTEL_LOG_TOOL_DETAILS`, `PALICODE_OTEL_LOG_TOOL_CONTENT`.

Exports use a 5-second timeout and run in the background; collector failures are
debug-logged and never block a turn. No telemetry is sent when disabled.
