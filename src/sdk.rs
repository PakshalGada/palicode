//! Rust SDK for the local `palicode serve` HTTP API.
//!
//! ```no_run
//! # async fn demo() -> anyhow::Result<()> {
//! let client = palicode::sdk::Client::new("http://127.0.0.1:8787", "token");
//! let session = client.create_session().await?;
//! let turn = client.send(&session.session_id, "run the tests").await?;
//! println!("{}", turn.result);
//! # Ok(()) }
//! ```

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Client {
    base_url: String,
    token: String,
    http: reqwest::Client,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Session {
    pub session_id: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Turn {
    pub session_id: String,
    pub result: String,
    pub turns: u64,
    #[serde(default)]
    pub steps: usize,
    #[serde(default)]
    pub tool_calls: usize,
    #[serde(default)]
    pub tokens: Value,
}

impl Client {
    pub fn new(base_url: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            token: token.into(),
            http: reqwest::Client::new(),
        }
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{}", self.base_url, path))
            .bearer_auth(&self.token)
    }

    pub async fn health(&self) -> Result<Value> {
        let response = self
            .http
            .get(format!("{}/health", self.base_url))
            .send()
            .await
            .context("health request failed")?;
        decode(response).await
    }

    pub async fn create_session(&self) -> Result<Session> {
        self.create_session_in(None).await
    }

    pub async fn create_session_in(&self, cwd: Option<&str>) -> Result<Session> {
        let mut body = serde_json::Map::new();
        if let Some(cwd) = cwd {
            body.insert("cwd".to_string(), Value::String(cwd.to_string()));
        }
        let response = self
            .request(reqwest::Method::POST, "/v1/sessions")
            .json(&Value::Object(body))
            .send()
            .await
            .context("create session request failed")?;
        decode(response).await
    }

    pub async fn list_sessions(&self) -> Result<Value> {
        let response = self
            .request(reqwest::Method::GET, "/v1/sessions")
            .send()
            .await
            .context("list sessions request failed")?;
        decode(response).await
    }

    pub async fn get_session(&self, session_id: &str) -> Result<Value> {
        let response = self
            .request(reqwest::Method::GET, &format!("/v1/sessions/{session_id}"))
            .send()
            .await
            .context("get session request failed")?;
        decode(response).await
    }

    pub async fn send(&self, session_id: &str, message: &str) -> Result<Turn> {
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/v1/sessions/{session_id}/messages"),
            )
            .json(&serde_json::json!({ "message": message, "wait": true }))
            .send()
            .await
            .context("send message request failed")?;
        decode(response).await
    }

    /// Queue a prompt without waiting for the turn to finish.
    pub async fn enqueue(&self, session_id: &str, message: &str) -> Result<Value> {
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/v1/sessions/{session_id}/messages"),
            )
            .json(&serde_json::json!({ "message": message, "wait": false }))
            .send()
            .await
            .context("enqueue message request failed")?;
        decode(response).await
    }

    pub async fn set_goal(
        &self,
        session_id: &str,
        objective: &str,
        max_rounds: usize,
    ) -> Result<Value> {
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/v1/sessions/{session_id}/goal"),
            )
            .json(&serde_json::json!({ "objective": objective, "max_rounds": max_rounds }))
            .send()
            .await
            .context("set goal request failed")?;
        decode(response).await
    }

    pub async fn clear_goal(&self, session_id: &str) -> Result<Value> {
        let response = self
            .request(
                reqwest::Method::DELETE,
                &format!("/v1/sessions/{session_id}/goal"),
            )
            .send()
            .await
            .context("clear goal request failed")?;
        decode(response).await
    }

    /// Switch the primary agent for a session.
    pub async fn set_agent(&self, session_id: &str, agent: &str) -> Result<Value> {
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/v1/sessions/{session_id}/agent"),
            )
            .json(&serde_json::json!({"agent": agent}))
            .send()
            .await
            .context("set agent request failed")?;
        decode(response).await
    }

    pub async fn interrupt(&self, session_id: &str) -> Result<Value> {
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/v1/sessions/{session_id}/interrupt"),
            )
            .send()
            .await
            .context("interrupt request failed")?;
        decode(response).await
    }

    pub async fn delete(&self, session_id: &str) -> Result<Value> {
        let response = self
            .request(
                reqwest::Method::DELETE,
                &format!("/v1/sessions/{session_id}"),
            )
            .send()
            .await
            .context("delete session request failed")?;
        decode(response).await
    }

    /// URL for the SSE event stream. Use any SSE client, or `curl -N`.
    pub fn events_url(&self, session_id: &str) -> String {
        format!("{}/v1/sessions/{session_id}/events", self.base_url)
    }

    /// URL for the all-session SSE snapshot stream.
    pub fn all_events_url(&self) -> String {
        format!("{}/v1/events", self.base_url)
    }
}

async fn decode<T: for<'de> Deserialize<'de>>(response: reqwest::Response) -> Result<T> {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let detail = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or(body);
        bail!("server returned {status}: {detail}");
    }
    serde_json::from_str(&body).with_context(|| {
        format!(
            "invalid JSON from server: {}",
            body.chars().take(200).collect::<String>()
        )
    })
}
