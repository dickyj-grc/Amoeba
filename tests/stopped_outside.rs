//! An app whose container was stopped outside Amoeba, while the gateway
//! still counts it as running, is started again on the next request instead
//! of answering 502 until its idle timer runs out.

use amoeba::apps::state::AppLifecycleState;
use amoeba::auth::jwt::local_engine;
use amoeba::lifecycle::container::ServiceRuntimeState;
use amoeba::routing::proxy::proxy_handler;
use amoeba::state::AppState;
use axum::{Router, routing::any};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::net::TcpListener;

const SECRET: &str = "test-stopped-outside-secret";

// @lat: [[gateway#App stopped outside Amoeba]]
#[tokio::test]
async fn an_app_that_vanished_is_marked_stopped_and_the_answer_is_retryable() {
    // A port nothing listens on: the "container" is gone.
    let dead_port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    std::fs::write(
        &catalog,
        json!({
            "version": 1,
            "machines": { "local": { "type": "vm", "drivers": ["docker"], "resources": {} } },
            "services": {
                "web": {
                    "placement": { "type": "vm", "ip": "127.0.0.1", "port": dead_port, "cooldown_seconds": 300 },
                    "container": { "image": "not-started-in-this-test" },
                    "permissions": { "read": ["analyst"] }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let state = AppState::new(
        catalog.to_str().unwrap(),
        "/nonexistent/users.json",
        Arc::new(local_engine(SECRET)),
        None,
    );
    state.set_app_state("web", Arc::new(AppLifecycleState::ready()));
    // The gateway believes it started the app a moment ago.
    let runtime = Arc::new(ServiceRuntimeState::new());
    runtime.touch();
    runtime.mark_running();
    state.runtime_states.store(Arc::new(HashMap::from([(
        "web".to_string(),
        runtime.clone(),
    )])));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new()
        .route("/v1/:service_name/*subpath", any(proxy_handler))
        .with_state(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let token = local_engine(SECRET)
        .issue_token(
            "ana",
            None,
            &["analyst".to_string()],
            std::time::Duration::from_secs(60),
        )
        .unwrap();
    let res = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/v1/web/x"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 503);
    assert_eq!(
        res.headers()
            .get("x-amoeba-rejection-reason")
            .and_then(|v| v.to_str().ok()),
        Some("app-restarting")
    );
    assert!(res.headers().contains_key("retry-after"));
    // The next request takes the start path.
    assert_eq!(runtime.is_running(), Some(false));

    // A WebSocket client finds out the same way.
    runtime.touch();
    runtime.mark_running();
    let res = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/v1/web/ws"))
        .bearer_auth(&token)
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 503);
    assert!(res.headers().contains_key("retry-after"));
    assert_eq!(runtime.is_running(), Some(false));
}
