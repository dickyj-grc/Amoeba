//! Task-aware scale-to-zero, end to end: MCP task handles in responses that
//! pass through the proxy keep the app held until the result is collected.

use amoeba::apps::state::AppLifecycleState;
use amoeba::auth::jwt::local_engine;
use amoeba::routing::proxy::proxy_handler;
use amoeba::state::AppState;
use axum::{
    Json, Router,
    response::IntoResponse,
    routing::{any, post},
};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::net::TcpListener;

const SECRET: &str = "test-tasks-secret";

async fn serve(app: Router) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

/// An MCP server that runs `tools/call` as a task: JSON for the task
/// handle, SSE for status, JSON for the result.
fn mcp_app() -> Router {
    Router::new().route(
        "/mcp",
        post(|Json(req): Json<Value>| async move {
            let id = req["id"].clone();
            match req["method"].as_str().unwrap_or_default() {
                "tools/call" => Json(json!({"jsonrpc":"2.0","id":id,"result":{"task":{
                    "taskId":"job-1","status":"working","ttl":600000,"pollInterval":1000}}}))
                .into_response(),
                "tasks/get" => (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    format!(
                        "event: message\ndata: {}\n\n",
                        json!({"jsonrpc":"2.0","id":id,"result":{"taskId":"job-1","status":"completed"}})
                    ),
                )
                    .into_response(),
                "tasks/result" => Json(json!({"jsonrpc":"2.0","id":id,"result":{
                    "content":[{"type":"text","text":"done"}],
                    "_meta":{"io.modelcontextprotocol/related-task":{"taskId":"job-1"}}}}))
                .into_response(),
                _ => Json(json!({"jsonrpc":"2.0","id":id,"result":{}})).into_response(),
            }
        }),
    )
}

fn token() -> String {
    local_engine(SECRET)
        .issue_token(
            "alice",
            None,
            &["analyst".into()],
            std::time::Duration::from_secs(600),
        )
        .unwrap()
}

// @lat: [[gateway#Task-aware scale-to-zero]]
#[tokio::test]
async fn a_task_holds_the_app_until_its_result_is_fetched() {
    let upstream = serve(mcp_app()).await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    std::fs::write(
        &catalog,
        json!({
            "version": 1,
            "machines": { "local": { "type": "vm", "drivers": ["docker"], "resources": {} } },
            "services": { "reports": {
                "placement": { "type": "vm", "ip": "127.0.0.1", "port": upstream, "cooldown_seconds": null },
                "container": { "image": "not-started-in-this-test" },
                "interface": { "type": "mcp", "path": "/mcp" },
                "permissions": { "read": ["analyst"], "add": ["analyst"] }
            }}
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
    state.set_app_state("reports", Arc::new(AppLifecycleState::ready()));
    let gw = serve(
        Router::new()
            .route("/v1/:service_name/*subpath", any(proxy_handler))
            .with_state(state.clone()),
    )
    .await;

    let client = reqwest::Client::new();
    let rpc = |method: &str, id: u64| {
        client
            .post(format!("http://127.0.0.1:{gw}/v1/reports/mcp"))
            .bearer_auth(token())
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":{}}))
            .send()
    };
    let now = || amoeba::lifecycle::container::now_unix();

    let created = rpc("tools/call", 1).await.unwrap().text().await.unwrap();
    assert!(created.contains("job-1"));
    assert!(
        state.tasks.holds("reports", now()),
        "the task holds the app"
    );

    // Finished, but the result has not been fetched: still held.
    let status = rpc("tasks/get", 2).await.unwrap().text().await.unwrap();
    assert!(status.contains("completed"));
    assert!(state.tasks.holds("reports", now()));

    rpc("tasks/result", 3).await.unwrap().text().await.unwrap();
    // The tap reports when the body ends; give the stream a moment to drop.
    for _ in 0..50 {
        if !state.tasks.holds("reports", now()) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        !state.tasks.holds("reports", now()),
        "result delivered: let go"
    );
}
