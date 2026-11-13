// Minimal TypeScript client for `palicode serve`.
// Usage: const client = new PalicodeClient("http://127.0.0.1:8787", token);

export interface Session {
  session_id: string;
  provider: string;
  model: string;
}

export interface Turn {
  session_id: string;
  result: string;
  turns: number;
  steps: number;
  tool_calls: number;
  tokens: Record<string, unknown>;
}

export class PalicodeClient {
  constructor(
    private readonly baseUrl: string,
    private readonly token: string,
  ) {}

  private async request<T>(path: string, init: RequestInit = {}): Promise<T> {
    const response = await fetch(`${this.baseUrl}${path}`, {
      ...init,
      headers: {
        authorization: `Bearer ${this.token}`,
        "content-type": "application/json",
        ...(init.headers ?? {}),
      },
    });
    const body = await response.json().catch(() => ({}));
    if (!response.ok) {
      throw new Error(`palicode ${response.status}: ${body.error ?? response.statusText}`);
    }
    return body as T;
  }

  health(): Promise<{ status: string; version: string }> {
    return fetch(`${this.baseUrl}/health`).then((response) => response.json());
  }

  createSession(cwd?: string): Promise<Session> {
    return this.request("/v1/sessions", {
      method: "POST",
      body: JSON.stringify(cwd ? { cwd } : {}),
    });
  }

  send(sessionId: string, message: string): Promise<Turn> {
    return this.request(`/v1/sessions/${sessionId}/messages`, {
      method: "POST",
      body: JSON.stringify({ message, wait: true }),
    });
  }

  interrupt(sessionId: string): Promise<unknown> {
    return this.request(`/v1/sessions/${sessionId}/interrupt`, { method: "POST" });
  }

  eventsUrl(sessionId: string): string {
    return `${this.baseUrl}/v1/sessions/${sessionId}/events`;
  }
}
