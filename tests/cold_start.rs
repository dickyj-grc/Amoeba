//! A cold start that outlasts `AMOEBA_COLD_START_MAX_WAIT_SECS` answers a
//! retryable error instead of holding the request, keeps starting in the
//! background, and the retry succeeds. Docker is a fake Engine API on
//! `tcp://` (via `DOCKER_HOST`), which also checks the gateway honours it.

use amoeba::apps::state::AppLifecycleState;
use amoeba::apps::tools::fingerprint;
use amoeba::auth::jwt::local_engine;
use amoeba::routing::hub;
use amoeba::routing::proxy::proxy_handler;
use amoeba::state::AppState;
use axum::{
    Json, Router,
    extract::Request,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

const SECRET: &str = "test-cold-start-secret";

async fn serve_on(listener: TcpListener, app: Router) {
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
}

async fn serve(app: Router) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    serve_on(listener, app).await;
    port
}

/// A port nothing listens on yet.
async fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

/// Just enough of the Docker Engine API for a create-and-start: no
/// container exists, create and start succeed. Records each call.
fn fake_docker(calls: Arc<Mutex<Vec<String>>>) -> Router {
    Router::new().fallback(move |req: Request| {
        let calls = calls.clone();
        async move {
            let call = format!("{} {}", req.method(), req.uri().path());
            calls.lock().unwrap().push(call.clone());
            let response: Response = if call.starts_with("GET") && call.ends_with("/json") {
                (
                    StatusCode::NOT_FOUND,
                    Json(json!({"message": "No such container"})),
                )
                    .into_response()
            } else if call.ends_with("/containers/create") {
                (
                    StatusCode::CREATED,
                    Json(json!({"Id": "fake", "Warnings": []})),
                )
                    .into_response()
            } else if call.ends_with("/start") {
                StatusCode::NO_CONTENT.into_response()
            } else {
                Json(json!({})).into_response()
            };
            response
        }
    })
}

fn creates(calls: &Mutex<Vec<String>>) -> usize {
    calls
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.ends_with("/containers/create"))
        .count()
}

/// Binds the app's port: from now on the cold start sees it ready.
async fn wake(port: u16) {
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    serve_on(
        listener,
        Router::new()
            .route("/hello", get(|| async { "hello" }))
            .route(
                "/mcp",
                post(|Json(req): Json<Value>| async move {
                    let result = match req["method"].as_str().unwrap_or_default() {
                        "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"slow","version":"1"}}),
                        "tools/call" => json!({"content":[{"type":"text","text":"ran open_page"}]}),
                        _ => json!({}),
                    };
                    Json(json!({"jsonrpc":"2.0","id":req["id"].clone(),"result":result}))
                }),
            ),
    )
    .await;
}

fn page_tool() -> Value {
    json!({"name":"open_page","description":"Open a page","inputSchema":{"type":"object"}})
}

async fn hub_call(port: u16) -> Value {
    let token = local_engine(SECRET)
        .issue_token(
            "alice",
            None,
            &["analyst".to_string()],
            Duration::from_secs(600),
        )
        .unwrap();
    reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}{}", hub::HUB_PATH))
        .bearer_auth(token)
        .json(
            &json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{
                "name":"call_tool",
                "arguments":{"service":"slow-mcp","tool":"open_page","arguments":{}}
            }}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

// @lat: [[gateway#Gateway#Cold start cap#Retry succeeds]]
#[tokio::test]
async fn a_cold_start_past_the_cap_answers_retry_and_the_retry_succeeds() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let docker_port = serve(fake_docker(calls.clone())).await;
    unsafe {
        std::env::set_var("DOCKER_HOST", format!("tcp://127.0.0.1:{docker_port}"));
        std::env::set_var("AMOEBA_READINESS_TIMEOUT_MS", "30000");
        std::env::set_var("AMOEBA_COLD_START_MAX_WAIT_SECS", "1");
        std::env::remove_var("AMOEBA_SELF_CONTAINER");
    }

    let http_port = free_port().await;
    let mcp_port = free_port().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    let pins = json!({"approved": {"open_page": fingerprint(&page_tool())}});
    std::fs::write(
        &catalog,
        json!({
            "version": 1,
            "machines": { "local": { "type": "vm", "drivers": ["docker"], "resources": {} } },
            "services": {
                "slow": {
                    "placement": { "type": "vm", "ip": "127.0.0.1", "port": http_port, "cooldown_seconds": 60 },
                    "container": { "image": "fake/slow" },
                    "public": true
                },
                "slow-mcp": {
                    "placement": { "type": "vm", "ip": "127.0.0.1", "port": mcp_port, "cooldown_seconds": 60 },
                    "container": { "image": "fake/slow-mcp" },
                    "interface": { "type": "mcp", "path": "/mcp" },
                    "permissions": { "add": ["analyst"] },
                    "tools": pins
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
    for name in ["slow", "slow-mcp"] {
        state.set_app_state(name, Arc::new(AppLifecycleState::ready()));
    }
    state.tool_index.update("slow-mcp", &[page_tool()]);
    let gateway = serve(
        Router::new()
            .route(hub::HUB_PATH, post(hub::handle))
            .route("/v1/:service_name/*subpath", any(proxy_handler))
            .with_state(state.clone()),
    )
    .await;
    let client = reqwest::Client::new();
    let hello = format!("http://127.0.0.1:{gateway}/v1/slow/hello");

    // Plain HTTP: 503 with Retry-After once the cap passes, not after the
    // 30 s readiness budget.
    let asked = Instant::now();
    let res = client.get(&hello).send().await.unwrap();
    assert_eq!(res.status(), 503);
    assert!(
        asked.elapsed() < Duration::from_secs(10),
        "waited past the cap"
    );
    assert_eq!(
        res.headers()["x-amoeba-rejection-reason"],
        "cold-start-pending"
    );
    assert_eq!(res.headers()["retry-after"], "5");
    assert_eq!(
        creates(&calls),
        1,
        "the driver started it through DOCKER_HOST"
    );

    // The start keeps going; once the app listens, the retry gets through
    // without a second create.
    wake(http_port).await;
    let res = client.get(&hello).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.text().await.unwrap(), "hello");
    assert_eq!(creates(&calls), 1, "the retry joined the first start");

    // The hub: a JSON-RPC error the client can retry.
    let reply = hub_call(gateway).await;
    assert_eq!(reply["error"]["code"], hub::RETRY_LATER_CODE, "{reply}");
    assert_eq!(reply["error"]["data"]["retryable"], true);
    assert_eq!(reply["error"]["data"]["retryAfterSeconds"], 5);

    wake(mcp_port).await;
    let reply = hub_call(gateway).await;
    assert_eq!(
        reply["result"]["content"][0]["text"], "ran open_page",
        "{reply}"
    );
}
