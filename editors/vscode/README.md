# palicode VS Code extension

Chat with the palicode agent and review its file edits in VS Code's diff editor.
The extension launches `palicode serve` automatically or connects to an
existing server.

## Build and test

The extension is plain JavaScript and has no npm dependencies:

```bash
cd editors/vscode
npm run check
npm test
```

## Run in VS Code

1. Build/install palicode so it is on `PATH` (`./install.sh` from the repo root).
2. Open this directory in VS Code and press F5, or:

```bash
code --extensionDevelopmentPath="$PWD/editors/vscode"
```

3. Run **palicode: Chat** from the command palette.

Settings:

- `palicode.binary` — path to the binary (default `palicode`).
- `palicode.serverUrl` — connect to an existing server, e.g.
  `http://127.0.0.1:8787`.
- `palicode.token` — bearer token (`$PALICODE_SERVER_TOKEN` is not read by the
  extension; set this or let the extension generate one).
- `palicode.autoOpenDiffs` — open changed files in the diff editor after a turn.

Commands:

- **palicode: Chat**
- **palicode: Ask About Selection**
- **palicode: Review Last Diffs**
- **palicode: Start Server**
- **palicode: Stop Server**

## Smoke check

```bash
# Terminal 1
palicode serve --port 8787
# token: pc_...

# Terminal 2
curl -s localhost:8787/health
```

In VS Code, set `palicode.serverUrl` to `http://127.0.0.1:8787` and
`palicode.token` to the printed token, then:

1. Run **palicode: Chat**.
2. Ask: `Create hello.txt containing "hello from palicode"`.
3. Approve the tool if prompted (server mode defaults to denied unless the
   server was started with `--yes` or `--mode full-auto`).
4. The changed file opens in the diff editor; **palicode: Review Last Diffs**
   reopens the most recent changes.

Diff review is read-only: palicode has already written the edit, so use
`/undo` in the agent or git to revert.

## Packaging and publishing

```bash
npm run package             # writes palicode-vscode-0.1.0.vsix
npx @vscode/vsce publish    # VS Code Marketplace (VSCE_PAT)
npx ovsx publish palicode-vscode.vsix  # Open VSX (OVSX_TOKEN)
```

The `vscode-v*` tag workflow (`.github/workflows/vscode.yml`) runs the tests,
builds a VSIX, uploads it as an artifact, and publishes when `VSCE_PAT` and/or
`OVSX_TOKEN` are configured.

## Files

- `extension.js` — activation, server lifecycle, chat webview, diff review.
- `lib/client.js` — `palicode serve` HTTP/SSE client.
- `lib/diff.js` — unified-diff parser for `vscode.diff` previews.
- `test/client.test.js` — session, prompt, SSE, and auth tests against a mock
  HTTP server.
- `test/diff.test.js` — unified-diff parsing tests.
