//! Opt-in OpenTelemetry OTLP/HTTP JSON export.
//!
//! This intentionally uses the OTLP JSON wire format over HTTP rather than the
//! heavy OpenTelemetry SDK. It keeps the default binary lean, works with any
//! OTLP/HTTP collector, and makes content gates explicit.

use crate::config::TelemetryConfig;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy)]
pub enum MetricValue {
    Int(i64),
    Double(f64),
}

#[derive(Clone)]
pub struct OtelExporter {
    endpoint: String,
    service_name: String,
    headers: Vec<(String, String)>,
    log_user_prompts: bool,
    log_tool_details: bool,
    log_tool_content: bool,
    client: reqwest::Client,
}

impl OtelExporter {
    pub fn from_config(config: &TelemetryConfig) -> Option<Self> {
        let env_enabled = std::env::var("PALICODE_OTEL").ok().is_some_and(|value| {
            matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
        });
        if !(config.enabled || env_enabled) {
            return None;
        }
        let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| config.endpoint.clone());
        let service_name = std::env::var("OTEL_SERVICE_NAME")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| config.service_name.clone());
        let mut headers: Vec<(String, String)> = config
            .headers
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if let Ok(raw) = std::env::var("OTEL_EXPORTER_OTLP_HEADERS") {
            for pair in raw.split(',') {
                if let Some((key, value)) = pair.split_once('=') {
                    headers.push((key.trim().to_string(), value.trim().to_string()));
                }
            }
        }
        Some(Self {
            endpoint: endpoint.trim_end_matches('/').to_string(),
            service_name,
            headers,
            log_user_prompts: config.log_user_prompts || env_true("PALICODE_OTEL_LOG_USER_PROMPTS"),
            log_tool_details: config.log_tool_details || env_true("PALICODE_OTEL_LOG_TOOL_DETAILS"),
            log_tool_content: config.log_tool_content || env_true("PALICODE_OTEL_LOG_TOOL_CONTENT"),
            client: reqwest::Client::new(),
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn user_prompt(&self, prompt: &str) -> Option<String> {
        self.log_user_prompts
            .then(|| crate::util::text::truncate_middle(prompt.trim(), 2_000))
    }

    pub fn tool_detail(&self, detail: &str) -> Option<String> {
        self.log_tool_details
            .then(|| crate::util::text::truncate_middle(detail.trim(), 2_000))
    }

    pub fn tool_content(&self, content: &str) -> Option<String> {
        self.log_tool_content
            .then(|| crate::util::text::truncate_middle(content.trim(), 2_000))
    }

    pub fn record_metric(
        &self,
        name: &'static str,
        value: MetricValue,
        unit: &'static str,
        attributes: Vec<(String, String)>,
    ) {
        let exporter = self.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(err) = exporter.export_metric(name, value, unit, attributes).await {
                    tracing::debug!(error = %err, "OTel metric export failed");
                }
            });
        }
    }

    pub fn record_log(&self, severity: u8, body: &'static str, attributes: Vec<(String, String)>) {
        let exporter = self.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(err) = exporter.export_log(severity, body, attributes).await {
                    tracing::debug!(error = %err, "OTel log export failed");
                }
            });
        }
    }

    pub async fn export_metric(
        &self,
        name: &'static str,
        value: MetricValue,
        unit: &'static str,
        attributes: Vec<(String, String)>,
    ) -> Result<()> {
        let point = match value {
            MetricValue::Int(value) => json!({
                "attributes": attrs(attributes),
                "timeUnixNano": now_nanos(),
                "asInt": value.to_string(),
            }),
            MetricValue::Double(value) => json!({
                "attributes": attrs(attributes),
                "timeUnixNano": now_nanos(),
                "asDouble": value,
            }),
        };
        let metric = match value {
            MetricValue::Int(_) => json!({
                "name": name,
                "unit": unit,
                "sum": {
                    "dataPoints": [point],
                    "aggregationTemporality": 1,
                    "isMonotonic": true
                }
            }),
            MetricValue::Double(_) => json!({
                "name": name,
                "unit": unit,
                "gauge": {"dataPoints": [point]}
            }),
        };
        let payload = json!({
            "resourceMetrics": [{
                "resource": self.resource(),
                "scopeMetrics": [{
                    "scope": {"name": "palicode"},
                    "metrics": [metric]
                }]
            }]
        });
        self.post("v1/metrics", &payload).await
    }

    pub async fn export_log(
        &self,
        severity: u8,
        body: &'static str,
        attributes: Vec<(String, String)>,
    ) -> Result<()> {
        let payload = json!({
            "resourceLogs": [{
                "resource": self.resource(),
                "scopeLogs": [{
                    "scope": {"name": "palicode"},
                    "logRecords": [{
                        "timeUnixNano": now_nanos(),
                        "severityNumber": severity,
                        "severityText": severity_text(severity),
                        "body": {"stringValue": body},
                        "attributes": attrs(attributes)
                    }]
                }]
            }]
        });
        self.post("v1/logs", &payload).await
    }

    async fn post(&self, path: &str, payload: &Value) -> Result<()> {
        let base = self.endpoint.strip_suffix("/v1").unwrap_or(&self.endpoint);
        let url = format!("{base}/{path}");
        let mut request = self
            .client
            .post(url)
            .timeout(std::time::Duration::from_secs(5))
            .header("content-type", "application/json")
            .json(payload);
        for (key, value) in &self.headers {
            request = request.header(key, value);
        }
        let response = request.send().await.context("OTLP export request failed")?;
        if !response.status().is_success() {
            anyhow::bail!("OTLP collector returned {}", response.status());
        }
        Ok(())
    }

    fn resource(&self) -> Value {
        json!({
            "attributes": attrs(vec![
                ("service.name".to_string(), self.service_name.clone()),
                ("service.version".to_string(), env!("CARGO_PKG_VERSION").to_string()),
                ("telemetry.sdk.name".to_string(), "palicode".to_string()),
                ("telemetry.sdk.language".to_string(), "rust".to_string()),
            ])
        })
    }
}

fn attrs(attributes: Vec<(String, String)>) -> Value {
    Value::Array(
        attributes
            .into_iter()
            .map(|(key, value)| {
                json!({
                    "key": key,
                    "value": {"stringValue": value}
                })
            })
            .collect(),
    )
}

fn now_nanos() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos().to_string())
        .unwrap_or_else(|_| "0".to_string())
}

fn severity_text(severity: u8) -> &'static str {
    match severity {
        1..=4 => "TRACE",
        5..=8 => "DEBUG",
        9..=12 => "INFO",
        13..=16 => "WARN",
        17..=20 => "ERROR",
        _ => "FATAL",
    }
}

fn env_true(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .is_some_and(|value| matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Bytes;
    use axum::routing::post;
    use std::sync::Arc;
    use std::sync::Mutex;
    use tokio::net::TcpListener;

    fn test_config(endpoint: String, prompts: bool, tool_content: bool) -> TelemetryConfig {
        TelemetryConfig {
            enabled: true,
            endpoint,
            service_name: "test".to_string(),
            headers: Default::default(),
            log_user_prompts: prompts,
            log_tool_details: false,
            log_tool_content: tool_content,
        }
    }

    #[test]
    fn content_gates_default_to_off() {
        let exporter = OtelExporter::from_config(&test_config(
            "http://127.0.0.1:4318".to_string(),
            false,
            false,
        ))
        .unwrap();
        assert!(exporter.user_prompt("secret prompt").is_none());
        assert!(exporter.tool_content("secret output").is_none());
    }

    #[tokio::test]
    async fn exports_otlp_json_metrics_and_logs() {
        let metrics = Arc::new(Mutex::new(Vec::<Value>::new()));
        let logs = Arc::new(Mutex::new(Vec::<Value>::new()));
        let metric_sink = Arc::clone(&metrics);
        let log_sink = Arc::clone(&logs);
        let app = Router::new()
            .route(
                "/v1/metrics",
                post(move |body: Bytes| {
                    let metric_sink = Arc::clone(&metric_sink);
                    async move {
                        let value: Value = serde_json::from_slice(&body).unwrap();
                        metric_sink.lock().unwrap().push(value);
                        axum::http::StatusCode::OK
                    }
                }),
            )
            .route(
                "/v1/logs",
                post(move |body: Bytes| {
                    let log_sink = Arc::clone(&log_sink);
                    async move {
                        let value: Value = serde_json::from_slice(&body).unwrap();
                        log_sink.lock().unwrap().push(value);
                        axum::http::StatusCode::OK
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let exporter =
            OtelExporter::from_config(&test_config(format!("http://{addr}"), true, false)).unwrap();
        exporter
            .export_metric(
                "palicode.tokens",
                MetricValue::Int(42),
                "1",
                vec![("session.id".to_string(), "s1".to_string())],
            )
            .await
            .unwrap();
        exporter
            .export_log(
                9,
                "turn.start",
                vec![("session.id".to_string(), "s1".to_string())],
            )
            .await
            .unwrap();

        let metrics = metrics.lock().unwrap();
        assert_eq!(metrics.len(), 1);
        let metric = &metrics[0]["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0];
        assert_eq!(metric["name"], "palicode.tokens");
        assert_eq!(metric["sum"]["dataPoints"][0]["asInt"], "42");
        assert_eq!(
            metric["sum"]["dataPoints"][0]["attributes"][0]["key"],
            "session.id"
        );
        let logs = logs.lock().unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(
            logs[0]["resourceLogs"][0]["scopeLogs"][0]["logRecords"][0]["body"]["stringValue"],
            "turn.start"
        );
    }
}
