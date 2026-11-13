'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const http = require('node:http');
const { PalicodeClient } = require('../lib/client');

function startServer() {
  return new Promise((resolve) => {
    const server = http.createServer((request, response) => {
      if (request.method === 'GET' && request.url === '/health') {
        response.writeHead(200, { 'content-type': 'application/json' });
        response.end(JSON.stringify({ status: 'ok' }));
        return;
      }
      if (request.headers.authorization !== 'Bearer test-token') {
        response.writeHead(401, { 'content-type': 'application/json' });
        response.end(JSON.stringify({ error: 'unauthorized' }));
        return;
      }
      if (request.method === 'GET' && request.url === '/v1/sessions/s1/events') {
        response.writeHead(200, {
          'content-type': 'text/event-stream',
          'cache-control': 'no-cache',
        });
        response.write(
          'event: agent\ndata: {"type":"turn_started","message":"hi"}\n\n',
        );
        response.write(
          'event: agent\ndata: {"type":"text_delta","text":"hello"}\n\n',
        );
        response.end();
        return;
      }
      if (request.method === 'POST' && request.url === '/v1/sessions') {
        let body = '';
        request.on('data', (chunk) => {
          body += chunk;
        });
        request.on('end', () => {
          const parsed = body ? JSON.parse(body) : {};
          response.writeHead(200, { 'content-type': 'application/json' });
          response.end(
            JSON.stringify({
              session_id: 's1',
              provider: 'mock',
              model: 'mock',
              cwd: parsed.cwd || '',
            }),
          );
        });
        return;
      }
      if (request.method === 'POST' && request.url === '/v1/sessions/s1/messages') {
        let body = '';
        request.on('data', (chunk) => {
          body += chunk;
        });
        request.on('end', () => {
          const parsed = JSON.parse(body);
          response.writeHead(200, { 'content-type': 'application/json' });
          response.end(
            JSON.stringify({
              session_id: 's1',
              result: `echo: ${parsed.message}`,
              turns: 1,
            }),
          );
        });
        return;
      }
      response.writeHead(404);
      response.end();
    });
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      resolve({ server, baseUrl: `http://127.0.0.1:${port}` });
    });
  });
}

test('creates a session, sends a prompt, and streams SSE events', async () => {
  const { server, baseUrl } = await startServer();
  try {
    const client = new PalicodeClient(baseUrl, 'test-token');
    assert.deepEqual(await client.health(), { status: 'ok' });

    const session = await client.createSession('/tmp/project');
    assert.equal(session.session_id, 's1');
    assert.equal(session.cwd, '/tmp/project');

    const turn = await client.send('s1', 'hi');
    assert.equal(turn.result, 'echo: hi');

    const events = [];
    await client.streamEvents('s1', (event) => events.push(event));
    assert.equal(events.length, 2);
    assert.equal(events[0].type, 'turn_started');
    assert.equal(events[1].type, 'text_delta');
    assert.equal(events[1].text, 'hello');
  } finally {
    server.close();
  }
});

test('rejects requests with the wrong token', async () => {
  const { server, baseUrl } = await startServer();
  try {
    const client = new PalicodeClient(baseUrl, 'wrong-token');
    await assert.rejects(() => client.createSession('/tmp'), /401/);
  } finally {
    server.close();
  }
});
