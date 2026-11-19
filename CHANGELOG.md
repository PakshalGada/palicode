# Changelog

## Unreleased

- Automatic models.dev catalog refresh (24-hour TTL, background, offline-safe)
  and provider-aware model matching, so context windows, pricing, and
  capabilities match models.dev for bare and provider-prefixed model ids.
  `palicode models` now prints each model's context window.
- Shared background session service behind `palicode serve`, with queued turns,
  goals, SSE snapshots, and the `palicode pair` browser dashboard.
- Multi-session dashboard, goal loops, and dependency-aware workflows.
- OAuth login for xAI with browser/device flows and automatic refresh.
- models.dev catalog refresh with offline fallback.
- Plugin lifecycle and marketplace support.
- Session import from Claude Code, Codex, and OpenCode V2.
- `palicode update --check` / `palicode update` with SHA-256 verification.
- MIT license, Cargo release metadata, and GitHub Release publishing.

## 0.6.3

- Initial public baseline.
