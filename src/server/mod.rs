//! Local HTTP API and browser dashboard for `palicode serve` / `palicode pair`.
//!
//! Endpoints (JSON unless noted):
//! - `GET  /health`
//! - `GET  /`                                  browser dashboard (no auth)
//! - `GET  /v1/sessions`
//! - `POST /v1/sessions`                       `{cwd?, title?, system_prompt?}`
//! - `GET  /v1/sessions/:id`
//! - `POST /v1/sessions/:id/messages`          `{message, wait?}` (queues by default)
//! - `POST /v1/sessions/:id/interrupt`
//! - `POST /v1/sessions/:id/goal`              `{objective, max_rounds?}`
//! - `DELETE /v1/sessions/:id/goal`
//! - `POST /v1/sessions/:id/pin`               `{pinned}`
//! - `POST /v1/sessions/:id/archive`           `{archived}`
//! - `POST /v1/sessions/:id/rename`            `{title}`
//! - `GET  /v1/sessions/:id/events`            Server-Sent Events
//! - `GET  /v1/events`                         all-session Server-Sent Events
//! - `DELETE /v1/sessions/:id`
//!
//! Every `/v1` route requires `Authorization: Bearer <token>` or
//! `X-Palicode-Token: <token>`.

use crate::background::{NewSessionOptions, SessionEvent, SessionManager, SessionSnapshot};
use crate::config::Config;
use crate::provider;
use crate::state::StateStore;
use crate::tools::ToolContext;
use anyhow::{Context, Result};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_stream::wrappers::BroadcastStream;

#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub host: String,
    pub port: u16,
    pub token: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 8787,
            token: None,
            provider: None,
            model: None,
        }
    }
}

pub struct AppState {
    token: String,
    manager: Arc<SessionManager>,
    base_cwd: PathBuf,
}

/// Build server state, resolving the configured provider once and handing all
/// session ownership to the shared background manager.
pub async fn build_state(
    config: Config,
    ctx: ToolContext,
    options: &ServerOptions,
) -> Result<Arc<AppState>> {
    build_state_with_store(config, ctx, options, StateStore::open().ok()).await
}

/// Build state with an explicit store, used by tests and embedders.
pub async fn build_state_with_store(
    config: Config,
    ctx: ToolContext,
    options: &ServerOptions,
    store: Option<StateStore>,
) -> Result<Arc<AppState>> {
    let resolved = provider::resolve(
        &config,
        options.provider.as_deref(),
        options.model.as_deref(),
    )
    .await?;
    let token = options
        .token
        .clone()
        .filter(|token| !token.trim().is_empty())
        .or_else(|| {
            std::env::var("PALICODE_SERVER_TOKEN")
                .ok()
                .filter(|token| !token.trim().is_empty())
        })
        .unwrap_or_else(|| format!("pc_{}", uuid::Uuid::new_v4().simple()));
    let manager = SessionManager::new(
        config,
        ctx.clone(),
        resolved.provider,
        resolved.model,
        store,
    );
    Ok(Arc::new(AppState {
        token,
        manager: Arc::new(manager),
        base_cwd: ctx.cwd,
    }))
}

pub fn app(state: Arc<AppState>) -> Router {
    let protected = Router::new()
        .route("/v1/sessions", get(list_sessions).post(create_session))
        .route("/v1/sessions/{id}", get(get_session).delete(delete_session))
        .route("/v1/sessions/{id}/messages", post(send_message))
        .route("/v1/sessions/{id}/interrupt", post(interrupt_session))
        .route("/v1/sessions/{id}/agent", post(set_agent))
        .route("/v1/sessions/{id}/goal", post(set_goal).delete(clear_goal))
        .route("/v1/sessions/{id}/goal/pause", post(pause_goal))
        .route("/v1/sessions/{id}/goal/resume", post(resume_goal))
        .route("/v1/sessions/{id}/goal/stop", post(stop_goal))
        .route("/v1/sessions/{id}/pin", post(set_pinned))
        .route("/v1/sessions/{id}/archive", post(set_archived))
        .route("/v1/sessions/{id}/rename", post(rename_session))
        .route("/v1/sessions/{id}/events", get(session_events))
        .route("/v1/events", get(all_events))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_token));

    Router::new()
        .route("/health", get(health))
        .route("/", get(index))
        .merge(protected)
        .with_state(state)
}

/// Bind and serve until Ctrl-C.
pub async fn run(config: Config, ctx: ToolContext, options: ServerOptions) -> Result<()> {
    serve(config, ctx, options, false).await
}

/// Start the server and print/open a one-time browser dashboard URL.
pub async fn run_pair(config: Config, ctx: ToolContext, options: ServerOptions) -> Result<()> {
    serve(config, ctx, options, true).await
}

async fn serve(config: Config, ctx: ToolContext, options: ServerOptions, pair: bool) -> Result<()> {
    let state = build_state(config, ctx, &options).await?;
    let listener = TcpListener::bind((options.host.as_str(), options.port))
        .await
        .with_context(|| format!("cannot bind {}:{}", options.host, options.port))?;
    let addr = listener.local_addr()?;
    if pair {
        let url = format!("http://{addr}/?token={}", state.token);
        println!("palicode pair listening on {url}");
        println!("token: {}", state.token);
        open_browser(&url);
    } else {
        println!("palicode serve listening on http://{addr}");
        println!("token: {}", state.token);
        println!("health: http://{addr}/health");
        println!("dashboard: http://{addr}/?token={}", state.token);
    }
    axum::serve(listener, app(state))
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("server stopped with an error")
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

fn token_valid(headers: &HeaderMap, expected: &str) -> bool {
    if let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        && let Some(token) = value.strip_prefix("Bearer ")
        && token == expected
    {
        return true;
    }
    headers
        .get("x-palicode-token")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|token| token == expected)
}

async fn require_token(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    if token_valid(request.headers(), &state.token) {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "unauthorized", "hint": "send Authorization: Bearer <token>"})),
        )
            .into_response()
    }
}

async fn health() -> Json<Value> {
    Json(json!({
        "status": "ok",
        "name": "palicode",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

#[derive(Debug, Deserialize, Default)]
struct CreateSession {
    cwd: Option<String>,
    title: Option<String>,
    system_prompt: Option<String>,
}

async fn create_session(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateSession>,
) -> Result<Json<Value>, ApiError> {
    let cwd = body
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .map(|cwd| {
            let path = std::path::Path::new(cwd);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                state.base_cwd.join(path)
            }
        });
    let snapshot = state
        .manager
        .create_session(NewSessionOptions {
            title: body.title,
            cwd,
            system_prompt: body.system_prompt,
            ..NewSessionOptions::default()
        })
        .await
        .map_err(ApiError::from)?;
    Ok(Json(session_json(&snapshot)))
}

async fn list_sessions(State(state): State<Arc<AppState>>) -> Json<Value> {
    let sessions: Vec<Value> = state
        .manager
        .list()
        .await
        .iter()
        .map(session_json)
        .collect();
    Json(json!({"sessions": sessions}))
}

async fn get_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let snapshot = state
        .manager
        .get(&id)
        .await
        .ok_or_else(|| ApiError::not_found("unknown session"))?;
    Ok(Json(session_json(&snapshot)))
}

#[derive(Debug, Deserialize)]
struct SetAgent {
    agent: String,
}

async fn set_agent(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<SetAgent>,
) -> Result<Json<Value>, ApiError> {
    let agent = body.agent.trim();
    if agent.is_empty() {
        return Err(ApiError::bad_request("agent must not be empty"));
    }
    state
        .manager
        .set_agent(&id, agent)
        .await
        .map_err(ApiError::from)?;
    let snapshot = state
        .manager
        .get(&id)
        .await
        .ok_or_else(|| ApiError::not_found("unknown session"))?;
    Ok(Json(session_json(&snapshot)))
}

#[derive(Debug, Deserialize)]
struct SendMessage {
    message: String,
    /// `true` waits for the turn and returns its result. Defaults to queueing.
    #[serde(default)]
    wait: Option<bool>,
}

async fn send_message(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<SendMessage>,
) -> Result<Json<Value>, ApiError> {
    let message = body.message.trim().to_string();
    if message.is_empty() {
        return Err(ApiError::bad_request("message must not be empty"));
    }
    let before = state
        .manager
        .get(&id)
        .await
        .ok_or_else(|| ApiError::not_found("unknown session"))?
        .turns;
    state
        .manager
        .enqueue(&id, message)
        .await
        .map_err(ApiError::from)?;
    let queued = state.manager.get(&id).await;
    if body.wait != Some(true) {
        return Ok(Json(json!({
            "type": "queued",
            "session_id": id,
            "queue": queued.as_ref().map(|snapshot| snapshot.queue).unwrap_or(0),
            "session": queued.as_ref().map(session_json),
        })));
    }
    let snapshot = state
        .manager
        .wait_for_turn(&id, before, Duration::from_secs(300))
        .await
        .map_err(ApiError::from)?;
    let turn = snapshot
        .last_turn
        .clone()
        .ok_or_else(|| ApiError::from(anyhow::anyhow!("turn finished without a result")))?;
    Ok(Json(json!({
        "type": "turn_finished",
        "session_id": id,
        "result": turn.text,
        "turns": turn.turns,
        "steps": turn.steps,
        "tool_calls": turn.tool_calls,
        "tokens": {
            "input": turn.prompt_tokens,
            "output": turn.completion_tokens,
            "cost_usd": turn.cost_usd,
        },
        "session": session_json(&snapshot),
    })))
}

async fn interrupt_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state.manager.interrupt(&id).await.map_err(ApiError::from)?;
    Ok(Json(json!({"session_id": id, "interrupted": true})))
}

#[derive(Debug, Deserialize)]
struct GoalRequest {
    objective: String,
    #[serde(default)]
    max_rounds: Option<usize>,
}

async fn set_goal(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<GoalRequest>,
) -> Result<Json<Value>, ApiError> {
    state
        .manager
        .set_goal(&id, &body.objective, body.max_rounds.unwrap_or(8))
        .await
        .map_err(ApiError::from)?;
    let snapshot = state
        .manager
        .get(&id)
        .await
        .ok_or_else(|| ApiError::not_found("unknown session"))?;
    Ok(Json(session_json(&snapshot)))
}

async fn clear_goal(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state
        .manager
        .clear_goal(&id)
        .await
        .map_err(ApiError::from)?;
    let snapshot = state
        .manager
        .get(&id)
        .await
        .ok_or_else(|| ApiError::not_found("unknown session"))?;
    Ok(Json(session_json(&snapshot)))
}

async fn pause_goal(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state
        .manager
        .pause_goal(&id)
        .await
        .map_err(ApiError::from)?;
    let snapshot = state
        .manager
        .get(&id)
        .await
        .ok_or_else(|| ApiError::not_found("unknown session"))?;
    Ok(Json(session_json(&snapshot)))
}

async fn resume_goal(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state
        .manager
        .resume_goal(&id)
        .await
        .map_err(ApiError::from)?;
    let snapshot = state
        .manager
        .get(&id)
        .await
        .ok_or_else(|| ApiError::not_found("unknown session"))?;
    Ok(Json(session_json(&snapshot)))
}

async fn stop_goal(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state.manager.stop_goal(&id).await.map_err(ApiError::from)?;
    let snapshot = state
        .manager
        .get(&id)
        .await
        .ok_or_else(|| ApiError::not_found("unknown session"))?;
    Ok(Json(session_json(&snapshot)))
}

#[derive(Debug, Deserialize)]
struct PinRequest {
    pinned: bool,
}

async fn set_pinned(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<PinRequest>,
) -> Result<Json<Value>, ApiError> {
    state
        .manager
        .set_pinned(&id, body.pinned)
        .await
        .map_err(ApiError::from)?;
    let snapshot = state
        .manager
        .get(&id)
        .await
        .ok_or_else(|| ApiError::not_found("unknown session"))?;
    Ok(Json(session_json(&snapshot)))
}

#[derive(Debug, Deserialize)]
struct ArchiveRequest {
    archived: bool,
}

async fn set_archived(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<ArchiveRequest>,
) -> Result<Json<Value>, ApiError> {
    state
        .manager
        .set_archived(&id, body.archived)
        .await
        .map_err(ApiError::from)?;
    let snapshot = state
        .manager
        .get(&id)
        .await
        .ok_or_else(|| ApiError::not_found("unknown session"))?;
    Ok(Json(session_json(&snapshot)))
}

#[derive(Debug, Deserialize)]
struct RenameRequest {
    title: String,
}

async fn rename_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<RenameRequest>,
) -> Result<Json<Value>, ApiError> {
    state
        .manager
        .rename(&id, &body.title)
        .await
        .map_err(ApiError::from)?;
    let snapshot = state
        .manager
        .get(&id)
        .await
        .ok_or_else(|| ApiError::not_found("unknown session"))?;
    Ok(Json(session_json(&snapshot)))
}

async fn delete_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state.manager.remove(&id).await.map_err(ApiError::from)?;
    Ok(Json(json!({"session_id": id, "deleted": true})))
}

async fn session_events(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>>, ApiError> {
    if state.manager.get(&id).await.is_none() {
        return Err(ApiError::not_found("unknown session"));
    }
    let manager = Arc::clone(&state.manager);
    let stream = BroadcastStream::new(manager.subscribe()).filter_map(move |event| {
        let manager = Arc::clone(&manager);
        let target = id.clone();
        async move {
            match event {
                Ok(SessionEvent::Changed(changed)) if changed == target => {
                    let snapshot = manager.get(&target).await?;
                    let value = session_json(&snapshot);
                    Some(Ok(Event::default()
                        .event("session")
                        .json_data(value)
                        .ok()?))
                }
                Ok(SessionEvent::Error {
                    id: changed,
                    message,
                }) if changed == target => Some(Ok(Event::default()
                    .event("error")
                    .json_data(json!({"session_id": changed, "error": message}))
                    .ok()?)),
                _ => None,
            }
        }
    });
    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    ))
}

async fn all_events(
    State(state): State<Arc<AppState>>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let manager = Arc::clone(&state.manager);
    let stream = BroadcastStream::new(manager.subscribe()).filter_map(move |event| {
        let manager = Arc::clone(&manager);
        async move {
            match event {
                Ok(SessionEvent::Changed(id)) => {
                    let snapshot = manager.get(&id).await?;
                    let value = session_json(&snapshot);
                    Some(Ok(Event::default()
                        .event("session")
                        .json_data(value)
                        .ok()?))
                }
                Ok(SessionEvent::Error { id, message }) => Some(Ok(Event::default()
                    .event("error")
                    .json_data(json!({"session_id": id, "error": message}))
                    .ok()?)),
                Err(_) => None,
            }
        }
    });
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    )
}

fn session_json(snapshot: &SessionSnapshot) -> Value {
    let mut value = serde_json::to_value(snapshot).unwrap_or_else(|_| json!({}));
    if let Some(object) = value.as_object_mut() {
        object.insert("session_id".to_string(), json!(snapshot.id));
    }
    value
}

fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let command = ("open", vec![url]);
    #[cfg(target_os = "windows")]
    let command = ("cmd", vec!["/C", "start", "", url]);
    #[cfg(all(unix, not(target_os = "macos")))]
    let command = ("xdg-open", vec![url]);

    #[cfg(any(target_os = "macos", target_os = "windows", unix))]
    if let Err(err) = std::process::Command::new(command.0)
        .args(command.1)
        .spawn()
    {
        tracing::debug!(error = %err, "cannot open a browser; use the printed URL");
    }
}

pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: message.into(),
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("{error:#}"),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({"error": self.message}))).into_response()
    }
}

const INDEX_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>palicode dashboard</title>
<style>
  :root { color-scheme: dark; --bg:#11151c; --panel:#18202b; --line:#2b3645; --fg:#d8e0ea; --muted:#8b9bb0; --accent:#61dafb; --ok:#7ee787; --warn:#f2cc60; --bad:#ff7b72; }
  * { box-sizing: border-box; }
  body { margin:0; font:14px/1.45 ui-monospace,SFMono-Regular,Menlo,monospace; background:var(--bg); color:var(--fg); }
  header { display:flex; align-items:center; gap:12px; padding:14px 18px; border-bottom:1px solid var(--line); }
  h1 { font-size:16px; margin:0; color:var(--accent); }
  .muted { color:var(--muted); }
  main { padding:18px; max-width:1400px; margin:0 auto; }
  .bar { display:flex; gap:8px; flex-wrap:wrap; margin-bottom:12px; }
  button, input { font:inherit; color:var(--fg); background:var(--panel); border:1px solid var(--line); border-radius:6px; padding:7px 10px; }
  button { cursor:pointer; }
  button:hover { border-color:var(--accent); }
  input { flex:1; min-width:220px; }
  table { width:100%; border-collapse:collapse; background:var(--panel); border:1px solid var(--line); border-radius:8px; overflow:hidden; }
  th, td { text-align:left; padding:8px 10px; border-bottom:1px solid var(--line); vertical-align:top; }
  th { color:var(--muted); font-weight:600; font-size:12px; text-transform:uppercase; letter-spacing:.04em; }
  tr.session { cursor:pointer; }
  tr.session:hover, tr.session.selected { background:#202a38; }
  .status-idle { color:var(--ok); } .status-running { color:var(--warn); } .status-failed { color:var(--bad); } .status-stopped { color:var(--muted); }
  .goal { color:var(--accent); }
  pre { background:var(--panel); border:1px solid var(--line); border-radius:8px; padding:12px; overflow:auto; max-height:280px; }
  .error { color:var(--bad); }
</style>
</head>
<body>
<header>
  <h1>palicode</h1>
  <span class="muted" id="summary">connecting…</span>
  <span class="muted" id="token-state"></span>
</header>
<main>
  <div class="bar">
    <button id="new">New session</button>
    <button id="refresh">Refresh</button>
  </div>
  <table>
    <thead><tr><th>Status</th><th>Title</th><th>Queue</th><th>Turns</th><th>Goal</th><th>Model</th><th>Last activity</th></tr></thead>
    <tbody id="sessions"></tbody>
  </table>
  <div class="bar" style="margin-top:14px">
    <input id="prompt" placeholder="Prompt for the selected session…">
    <button id="send">Queue prompt</button>
    <button id="interrupt">Interrupt</button>
  </div>
  <div class="bar">
    <input id="goal" placeholder="Goal objective (8 rounds max)…">
    <button id="goal-set">Start goal</button>
    <button id="goal-clear">Clear goal</button>
  </div>
  <div class="error" id="error"></div>
  <pre id="detail">Select a session.</pre>
</main>
<script>
let token = new URLSearchParams(location.search).get('token') || localStorage.getItem('palicode-token') || '';
if (token) {
  localStorage.setItem('palicode-token', token);
  history.replaceState({}, '', location.pathname);
}
document.getElementById('token-state').textContent = token ? 'paired' : 'token required';
if (!token) {
  token = prompt('Paste the palicode server token') || '';
  if (token) localStorage.setItem('palicode-token', token);
}
let selected = null;
let sessions = [];

function esc(value) {
  return String(value ?? '').replace(/[&<>"']/g, ch => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[ch]));
}
async function api(path, options = {}) {
  const response = await fetch(path, {
    ...options,
    headers: { 'authorization': `Bearer ${token}`, 'content-type': 'application/json', ...(options.headers || {}) }
  });
  const body = await response.json().catch(() => ({}));
  if (!response.ok) throw new Error(body.error || response.statusText);
  return body;
}
function setError(message) { document.getElementById('error').textContent = message || ''; }

async function refresh() {
  try {
    const data = await api('/v1/sessions');
    sessions = data.sessions || [];
    if (!selected && sessions.length) selected = sessions[0].session_id;
    render();
    setError('');
  } catch (error) { setError(error.message); }
}
function render() {
  const body = document.getElementById('sessions');
  body.innerHTML = sessions.map(session => {
    const goal = session.goal ? `${esc(session.goal.status)} ${session.goal.rounds}/${session.goal.max_rounds}` : '';
    return `<tr class="session ${session.session_id === selected ? 'selected' : ''}" data-id="${esc(session.session_id)}">
      <td class="status-${esc(session.status)}">${esc(session.status)}</td>
      <td>${esc(session.title)}</td>
      <td>${esc(session.queue)}</td>
      <td>${esc(session.turns)}</td>
      <td class="goal">${goal}</td>
      <td>${esc(session.model)}</td>
      <td>${esc(session.last_activity)}</td>
    </tr>`;
  }).join('') || '<tr><td colspan="7" class="muted">No sessions yet.</td></tr>';
  document.getElementById('summary').textContent = `${sessions.length} sessions`;
  for (const row of body.querySelectorAll('tr.session')) {
    row.onclick = () => { selected = row.dataset.id; render(); showDetail(); };
  }
  if (selected) showDetail();
}
async function showDetail() {
  if (!selected) return;
  try {
    const session = await api(`/v1/sessions/${selected}`);
    document.getElementById('detail').textContent = JSON.stringify(session, null, 2);
  } catch (error) { setError(error.message); }
}
async function act(action) {
  try { await action(); await refresh(); } catch (error) { setError(error.message); }
}
document.getElementById('new').onclick = () => act(async () => { const s = await api('/v1/sessions', { method:'POST', body:'{}' }); selected = s.session_id; });
document.getElementById('refresh').onclick = refresh;
document.getElementById('send').onclick = () => act(async () => {
  const input = document.getElementById('prompt');
  if (!selected || !input.value.trim()) return;
  await api(`/v1/sessions/${selected}/messages`, { method:'POST', body: JSON.stringify({ message: input.value, wait: false }) });
  input.value = '';
});
document.getElementById('interrupt').onclick = () => act(async () => { if (selected) await api(`/v1/sessions/${selected}/interrupt`, { method:'POST' }); });
document.getElementById('goal-set').onclick = () => act(async () => {
  const input = document.getElementById('goal');
  if (!selected || !input.value.trim()) return;
  await api(`/v1/sessions/${selected}/goal`, { method:'POST', body: JSON.stringify({ objective: input.value, max_rounds: 8 }) });
  input.value = '';
});
document.getElementById('goal-clear').onclick = () => act(async () => { if (selected) await api(`/v1/sessions/${selected}/goal`, { method:'DELETE' }); });
setInterval(refresh, 1000);
refresh();
</script>
</body>
</html>"##;
