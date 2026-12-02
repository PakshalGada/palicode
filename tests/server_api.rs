//! End-to-end test for the local HTTP API.

use axum::Router;
use axum::response::IntoResponse;
use axum::response::sse::{Event, Sse};
use axum::routing::{get, post};
use futures_util::StreamExt;
use palicode::config::{Config, ProviderConfig};
use palicode::server::{self, ServerOptions};
use palicode::state::StateStore;
use palicode::tools::ToolContext;
use serde_json::json;
use std::convert::Infallible;
use std::time::Duration;
use tokio::net::TcpListener;

async fn mock_provider() -> String {
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(|| async {
                let chunks = vec![
                    Ok::<_, Infallible>(Event::default().data(
                        json!({"id":"1","choices":[{"index":0,"delta":{"content":"pong from mock provider"}}]})
                            .to_string(),
                    )),
                    Ok(Event::default().data(
                        json!({"id":"1","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                               "usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}})
                        .to_string(),
                    )),
                    Ok(Event::default().data("[DONE]")),
                ];
                Sse::new(futures_util::stream::iter(chunks)).into_response()
            }),
        )
        .route(
            "/v1/models",
            get(|| async { axum::Json(json!({"data": [{"id": "fake-model"}]})) }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

async fn spawn_palicode(base_url: String, cwd: &std::path::Path) -> String {
    let mut config = Config::default();
    config.general.default_provider = Some("mock".to_string());
    config.general.default_model = Some("fake-model".to_string());
    config.providers.list = vec![ProviderConfig {
        name: "mock".to_string(),
        kind: "openai_compatible".to_string(),
        base_url,
        api_key_env: String::new(),
        api_key: Some("test-key".to_string()),
        default_model: "fake-model".to_string(),
        models_url: None,
        enabled: true,
        stream_usage: true,
    }];
    let ctx = ToolContext::from_config_full(
        cwd,
        &config.tools,
        &config.web,
        &config.lsp,
        &config.sandbox,
        &config.mcp,
        true,
    )
    .unwrap();
    let store = StateStore::open_at(&cwd.join("state.db")).ok();
    let state = server::build_state_with_store(
        config,
        ctx,
        &ServerOptions {
            host: "127.0.0.1".to_string(),
            port: 0,
            token: Some("test-token".to_string()),
            provider: Some("mock".to_string()),
            model: Some("fake-model".to_string()),
        },
        store,
    )
    .await
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, server::app(state)).await;
    });
    format!("http://{addr}")
}

async fn wait_for_sessions(
    base: &str,
    client: &reqwest::Client,
    ids: &[String],
) -> serde_json::Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let listed = client
            .get(format!("{base}/v1/sessions"))
            .bearer_auth("test-token")
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        let sessions = listed["sessions"].as_array().cloned().unwrap_or_default();
        let done = ids.iter().all(|id| {
            sessions
                .iter()
                .find(|session| session["session_id"] == id.as_str())
                .is_some_and(|session| session["turns"].as_u64().unwrap_or(0) >= 1)
        });
        if done {
            return listed;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for sessions: {listed}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn multi_session_queue_goals_and_browser_dashboard() {
    let upstream = mock_provider().await;
    let dir = tempfile::tempdir().unwrap();
    let base = spawn_palicode(upstream, dir.path()).await;
    let client = reqwest::Client::new();

    let dashboard = client.get(format!("{base}/")).send().await.unwrap();
    assert!(dashboard.status().is_success());
    assert!(
        dashboard
            .text()
            .await
            .unwrap()
            .contains("palicode dashboard")
    );

    let mut ids = Vec::new();
    for _ in 0..2 {
        let created = client
            .post(format!("{base}/v1/sessions"))
            .bearer_auth("test-token")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        ids.push(created["session_id"].as_str().unwrap().to_string());
    }

    for (index, id) in ids.iter().enumerate() {
        let sent = client
            .post(format!("{base}/v1/sessions/{id}/messages"))
            .bearer_auth("test-token")
            .json(&json!({"message": format!("queued {index}"), "wait": false}))
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        assert_eq!(sent["type"], "queued");
        assert_eq!(sent["session_id"], id.as_str());
    }
    let listed = wait_for_sessions(&base, &client, &ids).await;
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 2);

    let pinned = client
        .post(format!("{base}/v1/sessions/{}/pin", ids[0]))
        .bearer_auth("test-token")
        .json(&json!({"pinned": true}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(pinned["pinned"], true);

    let archived = client
        .post(format!("{base}/v1/sessions/{}/archive", ids[1]))
        .bearer_auth("test-token")
        .json(&json!({"archived": true}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(archived["archived"], true);

    let renamed = client
        .post(format!("{base}/v1/sessions/{}/rename", ids[0]))
        .bearer_auth("test-token")
        .json(&json!({"title": "Renamed session"}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(renamed["title"], "Renamed session");

    let goal = client
        .post(format!("{base}/v1/sessions/{}/goal", ids[0]))
        .bearer_auth("test-token")
        .json(&json!({"objective": "keep going", "max_rounds": 1}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert!(
        matches!(
            goal["goal"]["status"].as_str(),
            Some("active") | Some("running") | Some("exhausted")
        ),
        "unexpected goal state: {goal}"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let session = client
            .get(format!("{base}/v1/sessions/{}", ids[0]))
            .bearer_auth("test-token")
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        if session["goal"]["status"] == "exhausted" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "goal did not finish: {session}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let cleared = client
        .delete(format!("{base}/v1/sessions/{}/goal", ids[0]))
        .bearer_auth("test-token")
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert!(cleared["goal"].is_null());
}

#[tokio::test]
async fn drives_one_turn_over_http_with_token_auth_and_sse() {
    let upstream = mock_provider().await;
    let dir = tempfile::tempdir().unwrap();
    let base = spawn_palicode(upstream, dir.path()).await;
    let client = reqwest::Client::new();

    let health = client.get(format!("{base}/health")).send().await.unwrap();
    assert!(health.status().is_success());
    assert!(health.text().await.unwrap().contains("palicode"));

    let unauthorized = client
        .post(format!("{base}/v1/sessions"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);

    let created = client
        .post(format!("{base}/v1/sessions"))
        .bearer_auth("test-token")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert!(
        created.status().is_success(),
        "create failed: {:?}",
        created.status()
    );
    let created: serde_json::Value = created.json().await.unwrap();
    let session_id = created["session_id"].as_str().unwrap().to_string();
    assert_eq!(created["model"], "fake-model");

    let mut events = client
        .get(format!("{base}/v1/sessions/{session_id}/events"))
        .bearer_auth("test-token")
        .send()
        .await
        .unwrap()
        .bytes_stream();
    // Give the SSE handler a moment to subscribe before the turn starts.
    tokio::time::sleep(Duration::from_millis(150)).await;

    let sent = client
        .post(format!("{base}/v1/sessions/{session_id}/messages"))
        .bearer_auth("test-token")
        .json(&json!({"message": "say pong", "wait": true}))
        .send()
        .await
        .unwrap();
    assert!(
        sent.status().is_success(),
        "send failed: {:?}",
        sent.status()
    );
    let sent: serde_json::Value = sent.json().await.unwrap();
    assert_eq!(sent["result"], "pong from mock provider");
    assert_eq!(sent["turns"], 1);
    assert_eq!(sent["tokens"]["input"], 2);

    let first_event = tokio::time::timeout(Duration::from_secs(5), events.next())
        .await
        .expect("timed out waiting for SSE")
        .expect("SSE stream ended")
        .unwrap();
    let text = String::from_utf8_lossy(&first_event);
    assert!(
        text.contains("session") || text.contains("error"),
        "unexpected SSE event: {text}"
    );
    assert!(
        text.contains("\"queue\"") && text.contains("\"goal\""),
        "SSE snapshot missing queue/goal: {text}"
    );

    let listed = client
        .get(format!("{base}/v1/sessions"))
        .bearer_auth("test-token")
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(listed["sessions"][0]["session_id"], session_id);

    // The Rust SDK uses the same endpoints and token.
    let sdk = palicode::sdk::Client::new(&base, "test-token");
    let sdk_session = sdk.create_session().await.unwrap();
    let turn = sdk
        .send(&sdk_session.session_id, "say pong again")
        .await
        .unwrap();
    assert_eq!(turn.result, "pong from mock provider");
    assert_eq!(turn.turns, 1);
    assert!(sdk.health().await.unwrap()["status"] == "ok");
}
