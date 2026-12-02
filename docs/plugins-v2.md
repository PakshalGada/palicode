# Plugin API v2

Plugins are JSON-RPC sidecars. No Node/JS runtime is embedded in palicode.

## Manifest

```toml
api_version = 2

[plugin]
name = "kit"
version = "1.2.0"
description = "Example plugin"
command = "python3"
args = ["-u", "plugin.py"]
permissions = ["fs:read", "http:fetch", "store"]
engines = { palicode = ">=0.6" }
timeout_secs = 30

[[plugin.tools]]
name = "inspect"
description = "Inspect a file"
read_only = true
```

`api_version = 2` requires `plugin.version`. Permissions are capabilities:
`fs:read`, `fs:write`, `http:fetch`, `process:run`, `store`, `session:read`.
Unknown permissions are rejected.

## Install records

`.palicode/plugins/.installed.toml` records source, target, version,
`sha256:<checksum>`, API version, permissions, and `enabled`. Disabled plugins
are skipped by the registry.

```bash
palicode plugin validate ./my-plugin
palicode plugin test kit
palicode plugin disable kit
palicode plugin enable kit
```

`plugin test` starts the sidecar and completes the `initialize` handshake.

## Host methods

While handling a `tools/call`, the sidecar may call the host:

| Method | Capability | Purpose |
|---|---|---|
| `fs/read` | `fs:read` | read a file under the workspace/plugin-data roots |
| `fs/write` | `fs:write` | write a file under those roots |
| `fs/list` | `fs:read` | list a directory |
| `fs/stat` | `fs:read` | file metadata |
| `http/fetch` | `http:fetch` | HTTP request with a 30s timeout |
| `process/run` | `process:run` | run a command with output caps |
| `store/get|set|delete` | `store` | plugin JSON key-value store |
| `session/info` | `session:read` | session id, cwd, model |
| `session/messages` | `session:read` | session messages (currently empty) |

Paths are confined to the workspace and the plugin data directory
(`PALICODE_PLUGIN_DATA`). A missing capability returns a JSON-RPC error.

## Lifecycle

The host sends `initialize` with the client version, API version, permissions,
and plugin data path, then `tools/call`. The process is lazy and killed on drop.
The bidirectional loop answers host requests while waiting for the tool
response.
