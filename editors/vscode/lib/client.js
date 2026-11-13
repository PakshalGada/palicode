'use strict';

/**
 * Minimal client for `palicode serve`.
 * Uses the global fetch shipped with modern Node / VS Code.
 */
class PalicodeClient {
  constructor(baseUrl, token) {
    this.baseUrl = String(baseUrl || '').replace(/\/+$/, '');
    this.token = String(token || '');
  }

  headers(extra = {}) {
    return {
      authorization: `Bearer ${this.token}`,
      'content-type': 'application/json',
      ...extra,
    };
  }

  async health() {
    const response = await fetch(`${this.baseUrl}/health`);
    if (!response.ok) {
      throw new Error(`health failed: ${response.status}`);
    }
    return response.json();
  }

  async createSession(cwd) {
    const response = await fetch(`${this.baseUrl}/v1/sessions`, {
      method: 'POST',
      headers: this.headers(),
      body: JSON.stringify(cwd ? { cwd } : {}),
    });
    return this.#decode(response);
  }

  async send(sessionId, message) {
    const response = await fetch(
      `${this.baseUrl}/v1/sessions/${encodeURIComponent(sessionId)}/messages`,
      {
        method: 'POST',
        headers: this.headers(),
        body: JSON.stringify({ message }),
      },
    );
    return this.#decode(response);
  }

  async interrupt(sessionId) {
    const response = await fetch(
      `${this.baseUrl}/v1/sessions/${encodeURIComponent(sessionId)}/interrupt`,
      { method: 'POST', headers: this.headers() },
    );
    return this.#decode(response);
  }

  /**
   * Stream SSE events. Resolves when the stream ends or the signal aborts.
   * `onOpen` fires once the response headers are available, so callers can
   * start a turn only after the subscription exists.
   */
  async streamEvents(sessionId, onEvent, signal, onOpen) {
    const response = await fetch(
      `${this.baseUrl}/v1/sessions/${encodeURIComponent(sessionId)}/events`,
      { headers: this.headers({ accept: 'text/event-stream' }), signal },
    );
    if (!response.ok) {
      throw new Error(`event stream failed: ${response.status}`);
    }
    if (onOpen) {
      onOpen();
    }
    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = '';
    try {
      while (true) {
        const { done, value } = await reader.read();
        if (done) {
          break;
        }
        buffer += decoder.decode(value, { stream: true });
        const blocks = buffer.split(/\r?\n\r?\n/);
        buffer = blocks.pop() || '';
        for (const block of blocks) {
          const data = block
            .split(/\r?\n/)
            .filter((line) => line.startsWith('data:'))
            .map((line) => line.slice(5).replace(/^ /, ''))
            .join('\n');
          if (!data) {
            continue;
          }
          try {
            onEvent(JSON.parse(data));
          } catch {
            // Ignore keep-alives and malformed frames.
          }
        }
      }
    } catch (error) {
      if (!signal || !signal.aborted) {
        throw error;
      }
    } finally {
      reader.releaseLock();
    }
  }

  async #decode(response) {
    const text = await response.text();
    let body = {};
    try {
      body = text ? JSON.parse(text) : {};
    } catch {
      body = { raw: text };
    }
    if (!response.ok) {
      throw new Error(`palicode ${response.status}: ${body.error || text}`);
    }
    return body;
  }
}

module.exports = { PalicodeClient };
