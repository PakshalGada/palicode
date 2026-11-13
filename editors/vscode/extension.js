'use strict';

const vscode = require('vscode');
const { spawn } = require('child_process');
const crypto = require('crypto');
const fs = require('fs');
const path = require('path');
const { PalicodeClient } = require('./lib/client');
const { parseUnifiedDiff } = require('./lib/diff');

let server = null;
let chatPanel = null;
let chatSession = null;
let lastDiffs = [];
let output = null;

function activate(context) {
  output = vscode.window.createOutputChannel('palicode');

  const status = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 10);
  status.text = '$(comment-discussion) palicode';
  status.tooltip = 'Open palicode chat';
  status.command = 'palicode.chat';
  status.show();
  context.subscriptions.push(status);

  context.subscriptions.push(
    vscode.commands.registerCommand('palicode.chat', () => openChat(context)),
    vscode.commands.registerCommand('palicode.startServer', async () => {
      const connection = await ensureServer(context);
      vscode.window.showInformationMessage(`palicode server: ${connection.baseUrl}`);
    }),
    vscode.commands.registerCommand('palicode.stopServer', () => {
      stopServer();
      vscode.window.showInformationMessage('palicode server stopped');
    }),
    vscode.commands.registerCommand('palicode.reviewDiffs', () =>
      reviewDiffs(context, lastDiffs),
    ),
    vscode.commands.registerCommand('palicode.askSelection', async () => {
      const editor = vscode.window.activeTextEditor;
      if (!editor) {
        vscode.window.showWarningMessage('Open a file first');
        return;
      }
      const selection = editor.document.getText(editor.selection).trim();
      if (!selection) {
        vscode.window.showWarningMessage('Select some code first');
        return;
      }
      await openChat(context);
      await sendPrompt(
        context,
        `Explain this ${editor.document.languageId} selection from ${vscode.workspace.asRelativePath(editor.document.uri)}:\n\n\`\`\`\n${selection}\n\`\`\``,
      );
    }),
    { dispose: stopServer },
  );
}

function deactivate() {
  stopServer();
}

function workspaceRoot() {
  const folder = vscode.workspace.workspaceFolders && vscode.workspace.workspaceFolders[0];
  return folder ? folder.uri.fsPath : process.cwd();
}

async function ensureServer(context) {
  const config = vscode.workspace.getConfiguration('palicode');
  const configuredUrl = String(config.get('serverUrl') || '').trim().replace(/\/+$/, '');
  if (configuredUrl) {
    return { baseUrl: configuredUrl, token: String(config.get('token') || '') };
  }
  if (server) {
    return server;
  }
  const binary = String(config.get('binary') || 'palicode');
  const token = String(config.get('token') || `pc_${crypto.randomUUID()}`);
  const child = spawn(binary, ['serve', '--port', '0', '--token', token], {
    cwd: workspaceRoot(),
    env: process.env,
  });
  output.appendLine(`starting: ${binary} serve --port 0`);
  child.stderr.on('data', (chunk) => output.append(chunk.toString()));
  const connection = await new Promise((resolve, reject) => {
    let buffer = '';
    let baseUrl = null;
    let resolvedToken = token;
    const timer = setTimeout(() => {
      stopServer();
      reject(new Error('palicode serve did not start within 10 seconds'));
    }, 10_000);
    const finish = () => {
      if (baseUrl) {
        clearTimeout(timer);
        resolve({ baseUrl, token: resolvedToken });
      }
    };
    child.stdout.on('data', (chunk) => {
      const text = chunk.toString();
      output.append(text);
      buffer += text;
      const urlMatch = buffer.match(/http:\/\/[^\s]+/);
      if (urlMatch) {
        baseUrl = urlMatch[0].replace(/\/+$/, '');
      }
      const tokenMatch = buffer.match(/token:\s*(\S+)/);
      if (tokenMatch) {
        resolvedToken = tokenMatch[1];
      }
      finish();
    });
    child.once('error', (error) => {
      clearTimeout(timer);
      reject(error);
    });
    child.once('exit', (code) => {
      clearTimeout(timer);
      if (code !== null) {
        reject(new Error(`palicode serve exited with code ${code}`));
      }
    });
    child.once('spawn', finish);
  });
  server = { ...connection, child };
  const client = new PalicodeClient(server.baseUrl, server.token);
  for (let attempt = 0; attempt < 40; attempt += 1) {
    try {
      await client.health();
      return server;
    } catch {
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
  }
  stopServer();
  throw new Error('palicode server is not healthy');
}

function stopServer() {
  if (server && server.child && !server.child.killed) {
    server.child.kill();
  }
  server = null;
  chatSession = null;
}

async function sessionFor(context, client) {
  const cwd = workspaceRoot();
  if (chatSession && chatSession.cwd === cwd && chatSession.client === client) {
    return chatSession;
  }
  const created = await client.createSession(cwd);
  chatSession = { id: created.session_id, client, cwd };
  output.appendLine(`session: ${chatSession.id}`);
  return chatSession;
}

async function openChat(context) {
  if (chatPanel) {
    chatPanel.reveal(vscode.ViewColumn.Beside);
    return;
  }
  chatPanel = vscode.window.createWebviewPanel(
    'palicode.chat',
    'palicode',
    vscode.ViewColumn.Beside,
    { enableScripts: true, retainContextWhenHidden: true },
  );
  chatPanel.webview.html = chatHtml(chatPanel.webview);
  chatPanel.onDidDispose(() => {
    chatPanel = null;
  }, null, context.subscriptions);
  chatPanel.webview.onDidReceiveMessage(
    async (message) => {
      if (!message || message.type !== 'prompt') {
        return;
      }
      await sendPrompt(context, String(message.text || ''));
    },
    null,
    context.subscriptions,
  );
}

async function sendPrompt(context, text) {
  if (!chatPanel || !text.trim()) {
    return;
  }
  if (!server) {
    // The webview posts a user message before this; keep the UI responsive.
    chatPanel.webview.postMessage({ type: 'activity', text: 'Starting palicode…' });
  }
  try {
    const connection = await ensureServer(context);
    const client = new PalicodeClient(connection.baseUrl, connection.token);
    const session = await sessionFor(context, client);
    const controller = new AbortController();
    const diffs = [];
    let opened;
    const ready = new Promise((resolve) => {
      opened = resolve;
    });
    const streaming = client
      .streamEvents(
        session.id,
        (event) => {
          if (!chatPanel) {
            return;
          }
          if (event.type === 'text_delta') {
            chatPanel.webview.postMessage({ type: 'delta', text: event.text });
          } else if (event.type === 'reasoning_delta') {
            chatPanel.webview.postMessage({ type: 'thinking', text: event.text });
          } else if (event.type === 'tool_call') {
            chatPanel.webview.postMessage({
              type: 'activity',
              text: `tool: ${event.name}`,
            });
          } else if (event.type === 'diff') {
            diffs.push(event);
          }
        },
        controller.signal,
        opened,
      )
      .catch((error) => {
        if (chatPanel && !controller.signal.aborted) {
          chatPanel.webview.postMessage({ type: 'error', text: String(error.message || error) });
        }
      });

    await ready;
    const response = await client.send(session.id, text);
    await new Promise((resolve) => setTimeout(resolve, 150));
    controller.abort();
    await streaming.catch(() => {});
    lastDiffs = diffs;
    if (chatPanel) {
      chatPanel.webview.postMessage({
        type: 'done',
        result: response.result || '',
        diffs: diffs.length,
      });
    }
    const config = vscode.workspace.getConfiguration('palicode');
    if (diffs.length > 0 && config.get('autoOpenDiffs', true)) {
      await reviewDiffs(context, diffs);
    }
  } catch (error) {
    if (chatPanel) {
      chatPanel.webview.postMessage({ type: 'error', text: String(error.message || error) });
    }
  }
}

async function reviewDiffs(context, diffs) {
  const entries = (diffs || []).flatMap((entry) =>
    parseUnifiedDiff(entry.diff || '').map((file) => ({ ...file, tool: entry.tool })),
  );
  if (entries.length === 0) {
    vscode.window.showInformationMessage('palicode: no diffs to review');
    return;
  }
  const storage = context.storageUri || context.globalStorageUri;
  const directory = vscode.Uri.joinPath(storage, 'diffs', String(Date.now()));
  await vscode.workspace.fs.createDirectory(directory);
  for (let index = 0; index < entries.length; index += 1) {
    const file = entries[index];
    const safe = (file.path || 'change').replace(/[\\/:*?"<>|]/g, '_');
    const oldUri = vscode.Uri.joinPath(directory, `${index}-${safe}.old`);
    const newUri = vscode.Uri.joinPath(directory, `${index}-${safe}.new`);
    await vscode.workspace.fs.writeFile(oldUri, Buffer.from(file.oldText, 'utf8'));
    await vscode.workspace.fs.writeFile(newUri, Buffer.from(file.newText, 'utf8'));
    await vscode.commands.executeCommand(
      'vscode.diff',
      oldUri,
      newUri,
      `palicode: ${file.path || 'change'}`,
    );
  }
}

function chatHtml(webview) {
  const nonce = crypto.randomBytes(16).toString('base64');
  const csp = [
    "default-src 'none'",
    "style-src 'unsafe-inline'",
    `script-src 'nonce-${nonce}'`,
  ].join('; ');
  return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta http-equiv="Content-Security-Policy" content="${csp}">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<style>
  body { font-family: var(--vscode-font-family); color: var(--vscode-foreground); padding: 12px; }
  #log { display: flex; flex-direction: column; gap: 10px; margin-bottom: 12px; }
  .user, .assistant, .activity, .error { padding: 8px 10px; border-radius: 6px; white-space: pre-wrap; }
  .user { background: var(--vscode-input-background); border-left: 3px solid var(--vscode-focusBorder); }
  .assistant { background: var(--vscode-editorWidget-background); }
  .activity { color: var(--vscode-descriptionForeground); font-size: 12px; }
  .thinking { color: var(--vscode-descriptionForeground); font-style: italic; }
  .error { color: var(--vscode-errorForeground); }
  #composer { display: flex; gap: 8px; }
  textarea { flex: 1; min-height: 64px; background: var(--vscode-input-background); color: var(--vscode-input-foreground);
             border: 1px solid var(--vscode-input-border); padding: 8px; font-family: inherit; }
  button { background: var(--vscode-button-background); color: var(--vscode-button-foreground); border: none;
           padding: 8px 14px; cursor: pointer; }
  button:hover { background: var(--vscode-button-hoverBackground); }
</style>
</head>
<body>
  <div id="log"></div>
  <div id="composer">
    <textarea id="prompt" placeholder="Ask palicode… (Ctrl+Enter to send)"></textarea>
    <button id="send">Send</button>
  </div>
<script nonce="${nonce}">
  const vscode = acquireVsCodeApi();
  const log = document.getElementById('log');
  const prompt = document.getElementById('prompt');
  let current = null;
  function append(kind, text) {
    const node = document.createElement('div');
    node.className = kind;
    node.textContent = text;
    log.appendChild(node);
    log.scrollTop = log.scrollHeight;
    return node;
  }
  function send() {
    const text = prompt.value.trim();
    if (!text) return;
    append('user', text);
    prompt.value = '';
    current = null;
    vscode.postMessage({ type: 'prompt', text });
  }
  document.getElementById('send').addEventListener('click', send);
  prompt.addEventListener('keydown', (event) => {
    if (event.key === 'Enter' && (event.ctrlKey || event.metaKey)) send();
  });
  window.addEventListener('message', (event) => {
    const message = event.data;
    if (message.type === 'delta') {
      if (!current) current = append('assistant', '');
      current.textContent += message.text;
      log.scrollTop = log.scrollHeight;
    } else if (message.type === 'thinking') {
      append('thinking', message.text);
    } else if (message.type === 'activity') {
      append('activity', message.text);
    } else if (message.type === 'error') {
      append('error', message.text);
    } else if (message.type === 'done') {
      current = null;
      if (message.diffs) append('activity', message.diffs + ' diff view(s) available (Review Diffs)');
    }
  });
</script>
</body>
</html>`;
}

module.exports = { activate, deactivate };
