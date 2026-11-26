# Integrations

## GitHub and GitLab

`palicode issue`, `palicode review`, and `palicode ci fix` use `gh` for GitHub
and `glab` for GitLab (detected from the URL or `PALICODE_FORGE=gitlab`).

```bash
palicode issue https://github.com/owner/repo/issues/42
palicode issue https://gitlab.com/group/project/-/issues/42
palicode review --pr 42
palicode ci fix --run 123456
```

All write actions require `--yes` or an interactive confirmation. See
`docs/github-actions.md` for workflow examples.

## MCP servers

The MCP client accepts stdio and HTTP servers under `[mcp.servers.<name>]`.
Useful servers:

```toml
# Browser / visual verification
[mcp.servers.playwright]
command = "npx"
args = ["-y", "@playwright/mcp@latest"]

# Issue trackers and observability (use the vendor's MCP server)
# [mcp.servers.jira]
# command = "npx"
# args = ["-y", "@modelcontextprotocol/server-jira"]
# [mcp.servers.sentry]
# command = "npx"
# args = ["-y", "@sentry/mcp-server"]
# [mcp.servers.grafana]
# url = "http://127.0.0.1:3000/api/mcp"
# transport = "http"
# headers = { Authorization = "Bearer ${GRAFANA_TOKEN}" }
```

Configure the server commands exactly as your vendor documents; the agent sees
their tools next to the built-in ones and can capture screenshots, assert on the
DOM, query issues, or pull production logs.

## Review skills

The starter pack includes `review`, `security-audit`, `test-gaps`,
`perf-profile`, `openapi-review`, `terraform-review`, and
`kubernetes-review` for API and infrastructure changes.

## IDEs

- VS Code: `editors/vscode` (chat panel over the local HTTP API).
- Neovim/Zed: use the Agent Client Protocol adapter: `palicode acp`.
- JetBrains: not implemented yet.

## Agent interop

A2A support is planned; today another agent can drive palicode through the HTTP
API/SDK or consume its tools through the MCP server above.

## Marketplace

Plugins and skills install from names, local directories, or git URLs:

```bash
palicode plugin install <name|dir|url>
palicode skill install <name|dir|url>
palicode skill pack install --user
```
