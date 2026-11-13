"""Minimal Python client for `palicode serve`."""

from __future__ import annotations

import json
import urllib.error
import urllib.request


class PalicodeError(RuntimeError):
    pass


class PalicodeClient:
    def __init__(self, base_url: str = "http://127.0.0.1:8787", token: str = "") -> None:
        self.base_url = base_url.rstrip("/")
        self.token = token

    def _request(self, method: str, path: str, body: dict | None = None) -> dict:
        data = json.dumps(body).encode() if body is not None else None
        request = urllib.request.Request(
            f"{self.base_url}{path}",
            data=data,
            method=method,
            headers={
                "authorization": f"Bearer {self.token}",
                "content-type": "application/json",
            },
        )
        try:
            with urllib.request.urlopen(request) as response:
                return json.loads(response.read())
        except urllib.error.HTTPError as error:
            detail = error.read().decode(errors="replace")
            raise PalicodeError(f"palicode {error.code}: {detail}") from error

    def health(self) -> dict:
        with urllib.request.urlopen(f"{self.base_url}/health") as response:
            return json.loads(response.read())

    def create_session(self, cwd: str | None = None) -> dict:
        return self._request("POST", "/v1/sessions", {"cwd": cwd} if cwd else {})

    def send(self, session_id: str, message: str) -> dict:
        return self._request(
            "POST",
            f"/v1/sessions/{session_id}/messages",
            {"message": message, "wait": True},
        )

    def interrupt(self, session_id: str) -> dict:
        return self._request("POST", f"/v1/sessions/{session_id}/interrupt")

    def events_url(self, session_id: str) -> str:
        return f"{self.base_url}/v1/sessions/{session_id}/events"
