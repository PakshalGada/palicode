//! End-to-end remote attach: the same backend used by `tui --server` and
//! `dashboard --server` talks to a real `palicode serve` state.

use axum::Router;
use axum::response::IntoResponse;
use axum::response::sse::{Event, Sse};
use axum::routing::{get, post};
use palicode::config::{Config, ProviderConfig};
use palicode::dashboard::DashboardBackend;
use palicode::remote::RemoteClient;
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

async fn spawn_server(base_url: String, cwd: &std::path::Path) -> String {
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
            token: Some("remote-token".to_string()),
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

#[tokio::test]
async fn remote_attach_lists_queues_goals_and_deletes_sessions() {
    let upstream = mock_provider().await;
    let dir = tempfile::tempdir().unwrap();
    let base = spawn_server(upstream, dir.path()).await;
    let client = RemoteClient::new(&base, "remote-token").unwrap();

    assert_eq!(client.health().await.unwrap()["status"], "ok");
    assert!(client.list_sessions().await.unwrap().is_empty());

    let unauthorized = RemoteClient::new(&base, "wrong-token").unwrap();
    let error = unauthorized.list_sessions().await.unwrap_err();
    assert!(error.to_string().contains("401"), "{error}");

    // Exercise the exact trait used by the dashboard/TUI remote path.
    let backend: &dyn DashboardBackend = &client;
    let session = backend.create().await.unwrap();
    assert_eq!(session.status, palicode::background::SessionStatus::Idle);
    backend.enqueue(&session.id, "say pong").await.unwrap();

    let finished = client
        .wait_for_turn(&session.id, 0, Duration::from_secs(8))
        .await
        .unwrap();
    assert_eq!(finished.turns, 1);
    assert_eq!(
        finished.last_turn.as_ref().map(|turn| turn.text.as_str()),
        Some("pong from mock provider")
    );

    backend.enqueue(&session.id, "queued second").await.unwrap();
    let queued = client.get_session(&session.id).await.unwrap();
    assert!(queued.queue >= 1 || queued.turns >= 2);

    client.set_goal(&session.id, "keep going", 1).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let snapshot = client.get_session(&session.id).await.unwrap();
        if snapshot
            .goal
            .as_ref()
            .is_some_and(|goal| goal.status == palicode::background::GoalStatus::Exhausted)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "goal did not exhaust: {snapshot:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    backend.clear_goal(&session.id).await.unwrap();
    assert!(
        client
            .get_session(&session.id)
            .await
            .unwrap()
            .goal
            .is_none()
    );

    backend.remove(&session.id).await.unwrap();
    assert!(client.list_sessions().await.unwrap().is_empty());
}
