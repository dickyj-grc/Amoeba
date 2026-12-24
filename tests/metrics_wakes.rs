//! `/metrics` counts each app a request wakes, with what came of that wake.
//!
//! One `/mcp` `tools/list` wakes every sleeping MCP app the caller may use
//! and still answers 200 when one of them fails to start, so neither the
//! request's status nor its total wake time says what happened to an app.
//! Docker is a fake Engine API on `tcp://` (via `DOCKER_HOST`), in a file of
//! its own because that variable is read by the whole process.

use amoeba::apps::state::AppLifecycleState;
use amoeba::auth::jwt::local_engine;
use amoeba::metering::metrics::Metrics;
use amoeba::routing::installed_mcp::mcp_handler;
use amoeba::state::AppState;
use axum::{
    Json, Router,
    body::Bytes,
    http::{Method, StatusCode, Uri},
    middleware,
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

const SECRET: &str = "test-metrics-wakes-secret";
/// The fake engine refuses to create a container from this image.
const BROKEN_IMAGE: &str = "fake/broken";

async fn serve(app: Router) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap()
    });
    port
}

/// Enough of the Docker Engine API for a create-and-start.
async fn fake_docker(method: Method, uri: Uri, body: Bytes) -> Response {
    let path = uri.path();
    if method == Method::GET && path.ends_with("/json") {
        let missing = json!({"message": "No such container"});
        (StatusCode::NOT_FOUND, Json(missing)).into_response()
    } else if path.ends_with("/containers/create") {
        if String::from_utf8_lossy(&body).contains(BROKEN_IMAGE) {
            let refused = json!({"message": "cannot create this container"});
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(refused)).into_response();
        }
        let created = json!({"Id": "fake", "Warnings": []});
        (StatusCode::CREATED, Json(created)).into_response()
    } else if path.ends_with("/start") {
        StatusCode::NO_CONTENT.into_response()
    } else {
        Json(json!({})).into_response()
    }
}

/// An MCP app without tools; only its wake matters here.
fn mcp_app() -> Router {
    Router::new().route(
        "/mcp",
        post(|Json(req): Json<Value>| async move {
            let result = match req["method"].as_str().unwrap_or_default() {
                "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"app","version":"1"}}),
                "tools/list" => json!({"tools":[]}),
                _ => json!({}),
            };
            Json(json!({"jsonrpc":"2.0","id":req["id"].clone(),"result":result}))
        }),
    )
}

/// `(service, result, count)` of every wake series, sorted.
fn wakes(text: &str) -> Vec<(String, String, u64)> {
    let label = |line: &str, name: &str| {
        let from = line.split(&format!("{name}=\"")).nth(1).unwrap();
        from.split('"').next().unwrap().to_string()
    };
    let mut found: Vec<_> = text
        .lines()
        .filter(|l| l.starts_with("amoeba_wake_duration_seconds_count{"))
        .map(|l| {
            let count = l.rsplit(' ').next().unwrap().parse().unwrap();
            (label(l, "service"), label(l, "result"), count)
        })
        .collect();
    found.sort();
    found
}

// @lat: [[gateway#Metrics#Every wake counts on its own]]
#[tokio::test]
async fn one_request_that_wakes_several_apps_counts_each_wake_and_its_result() {
    let docker = serve(Router::new().fallback(fake_docker)).await;
    unsafe {
        std::env::set_var("DOCKER_HOST", format!("tcp://127.0.0.1:{docker}"));
        std::env::set_var("AMOEBA_READINESS_TIMEOUT_MS", "10000");
        std::env::remove_var("AMOEBA_SELF_CONTAINER");
    }
    let mut services = serde_json::Map::new();
    for (name, image) in [
        ("alpha", "fake/alpha"),
        ("beta", "fake/beta"),
        ("broken", BROKEN_IMAGE),
    ] {
        let port = serve(mcp_app()).await;
        services.insert(
            name.into(),
            json!({
                "placement": { "type": "vm", "ip": "127.0.0.1", "port": port, "cooldown_seconds": 60 },
                "container": { "image": image },
                "interface": { "type": "mcp", "path": "/mcp" },
                "permissions": { "add": ["analyst"] },
                "tools": { "approved": {} }
            }),
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    let machines = json!({ "local": { "type": "vm", "drivers": ["docker"], "resources": {} } });
    let config = json!({ "version": 1, "machines": machines, "services": services });
    std::fs::write(&catalog, config.to_string()).unwrap();
    let state = AppState::new(
        catalog.to_str().unwrap(),
        "/nonexistent/users.json",
        Arc::new(local_engine(SECRET)),
        None,
    );
    for name in ["alpha", "beta", "broken"] {
        state.set_app_state(name, Arc::new(AppLifecycleState::ready()));
    }
    let _ = state.metrics.set(Arc::new(Metrics::new()));
    let gateway = serve(
        Router::new()
            .route("/mcp", post(mcp_handler))
            .layer(middleware::from_fn_with_state(
                state.clone(),
                amoeba::metering::request_log::request_record,
            ))
            .with_state(state.clone()),
    )
    .await;
    let token = local_engine(SECRET)
        .issue_token(
            "alice",
            None,
            &["analyst".to_string()],
            Duration::from_secs(600),
        )
        .unwrap();

    let res = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{gateway}/mcp"))
        .bearer_auth(&token)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "the list answers without the broken app");
    let _ = res.bytes().await;

    let text = state.metrics.get().unwrap().render(&state);
    let expected = [("alpha", "ok"), ("beta", "ok"), ("broken", "failed")]
        .map(|(service, result)| (service.to_string(), result.to_string(), 1));
    assert_eq!(wakes(&text), expected, "{text}");
}
