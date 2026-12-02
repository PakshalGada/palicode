//! Client for a remote `palicode serve` instance.
//!
//! Used by `palicode tui --server <url>` and `palicode dashboard --server
//! <url>` to attach to the shared background session manager.

use crate::background::SessionSnapshot;
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::time::Duration;

#[derive(Clone)]
pub struct RemoteClient {
    base_url: String,
    token: String,
    http: reqwest::Client,
}

impl RemoteClient {
    pub fn new(base_url: impl Into<String>, token: impl Into<String>) -> Result<Self> {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        if base_url.is_empty() {
            bail!("remote server URL must not be empty");
        }
        if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
            bail!("remote server URL must start with http:// or https://");
        }
        Ok(Self {
            base_url,
            token: token.into(),
            http: reqwest::Client::builder()
                .user_agent(format!("palicode/{}", env!("CARGO_PKG_VERSION")))
                .build()
                .context("cannot build remote HTTP client")?,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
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
            .context("remote health request failed")?;
        decode(response).await
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionSnapshot>> {
        let response = self
            .request(reqwest::Method::GET, "/v1/sessions")
            .send()
            .await
            .context("remote list sessions request failed")?;
        let value: Value = decode(response).await?;
        serde_json::from_value(
            value
                .get("sessions")
                .cloned()
                .unwrap_or(Value::Array(Vec::new())),
        )
        .context("invalid remote session list")
    }

    pub async fn create_session(&self) -> Result<SessionSnapshot> {
        let response = self
            .request(reqwest::Method::POST, "/v1/sessions")
            .json(&serde_json::json!({}))
            .send()
            .await
            .context("remote create session request failed")?;
        decode(response).await
    }

    pub async fn get_session(&self, id: &str) -> Result<SessionSnapshot> {
        let response = self
            .request(reqwest::Method::GET, &format!("/v1/sessions/{id}"))
            .send()
            .await
            .context("remote get session request failed")?;
        decode(response).await
    }

    pub async fn enqueue(&self, id: &str, message: &str) -> Result<Value> {
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/v1/sessions/{id}/messages"),
            )
            .json(&serde_json::json!({ "message": message, "wait": false }))
            .send()
            .await
            .context("remote enqueue request failed")?;
        decode(response).await
    }

    pub async fn interrupt(&self, id: &str) -> Result<Value> {
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/v1/sessions/{id}/interrupt"),
            )
            .send()
            .await
            .context("remote interrupt request failed")?;
        decode(response).await
    }

    pub async fn set_goal(&self, id: &str, objective: &str, max_rounds: usize) -> Result<Value> {
        let response = self
            .request(reqwest::Method::POST, &format!("/v1/sessions/{id}/goal"))
            .json(&serde_json::json!({ "objective": objective, "max_rounds": max_rounds }))
            .send()
            .await
            .context("remote set goal request failed")?;
        decode(response).await
    }

    pub async fn pause_goal(&self, id: &str) -> Result<Value> {
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/v1/sessions/{id}/goal/pause"),
            )
            .send()
            .await
            .context("remote pause goal request failed")?;
        decode(response).await
    }

    pub async fn resume_goal(&self, id: &str) -> Result<Value> {
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/v1/sessions/{id}/goal/resume"),
            )
            .send()
            .await
            .context("remote resume goal request failed")?;
        decode(response).await
    }

    pub async fn stop_goal(&self, id: &str) -> Result<Value> {
        let response = self
            .request(
                reqwest::Method::POST,
                &format!("/v1/sessions/{id}/goal/stop"),
            )
            .send()
            .await
            .context("remote stop goal request failed")?;
        decode(response).await
    }

    pub async fn clear_goal(&self, id: &str) -> Result<Value> {
        let response = self
            .request(reqwest::Method::DELETE, &format!("/v1/sessions/{id}/goal"))
            .send()
            .await
            .context("remote clear goal request failed")?;
        decode(response).await
    }

    pub async fn set_pinned(&self, id: &str, pinned: bool) -> Result<Value> {
        let response = self
            .request(reqwest::Method::POST, &format!("/v1/sessions/{id}/pin"))
            .json(&serde_json::json!({ "pinned": pinned }))
            .send()
            .await
            .context("remote pin request failed")?;
        decode(response).await
    }

    pub async fn set_archived(&self, id: &str, archived: bool) -> Result<Value> {
        let response = self
            .request(reqwest::Method::POST, &format!("/v1/sessions/{id}/archive"))
            .json(&serde_json::json!({ "archived": archived }))
            .send()
            .await
            .context("remote archive request failed")?;
        decode(response).await
    }

    pub async fn rename(&self, id: &str, title: &str) -> Result<Value> {
        let response = self
            .request(reqwest::Method::POST, &format!("/v1/sessions/{id}/rename"))
            .json(&serde_json::json!({ "title": title }))
            .send()
            .await
            .context("remote rename request failed")?;
        decode(response).await
    }

    pub async fn delete(&self, id: &str) -> Result<Value> {
        let response = self
            .request(reqwest::Method::DELETE, &format!("/v1/sessions/{id}"))
            .send()
            .await
            .context("remote delete session request failed")?;
        decode(response).await
    }

    pub async fn wait_for_turn(
        &self,
        id: &str,
        after_turns: usize,
        timeout: Duration,
    ) -> Result<SessionSnapshot> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let snapshot = self.get_session(id).await?;
            if snapshot.turns > after_turns {
                return Ok(snapshot);
            }
            if snapshot.status == crate::background::SessionStatus::Failed {
                bail!("remote session turn failed: {}", snapshot.last_activity);
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("timed out waiting for remote session '{id}'");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub fn events_url(&self, id: &str) -> String {
        format!("{}/v1/sessions/{id}/events", self.base_url)
    }

    pub fn all_events_url(&self) -> String {
        format!("{}/v1/events", self.base_url)
    }
}

async fn decode<T: for<'de> serde::Deserialize<'de>>(response: reqwest::Response) -> Result<T> {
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
        bail!("remote server returned {status}: {detail}");
    }
    serde_json::from_str(&body).with_context(|| format!("invalid JSON from remote server: {body}"))
}
