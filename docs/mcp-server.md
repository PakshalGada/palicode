# palicode as an MCP server

`palicode mcp serve` exposes the tool registry to any MCP client over stdio.
Read-only tools are exposed by default; mutating tools require `--full`.

```bash
palicode mcp serve            # read-only tools
palicode mcp serve --full     # include write/edit/shell tools
```

Example client configuration (Claude Desktop / OpenCode MCP):

```json
{
  "mcpServers": {
    "palicode": {
      "command": "palicode",
      "args": ["mcp", "serve"]
    }
  }
}
```

## Protocol

- stdio transport, newline-delimited JSON-RPC 2.0
- `initialize`, `ping`, `tools/list`, `tools/call`, `resources/list`,
  `prompts/list`
- protocol version `2024-11-05`

## Safety

- The server inherits the launching process's workspace and environment.
- Read-only mode filters the registry to tools with `read_only()` true.
- `--full` also applies the normal workspace path sandbox and per-tool limits,
  but intentionally has no interactive approval gate: only enable it for clients
  you trust.
- Tool output is returned as text; diffs are appended in a fenced block.
