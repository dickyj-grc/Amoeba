//! The flow guard through the real proxy: an agent that read untrusted
//! input and private data cannot then call an app that sends data out.

use amoeba::apps::state::AppLifecycleState;
use amoeba::auth::jwt::local_engine;
use amoeba::routing::installed_mcp::mcp_handler;
use amoeba::routing::proxy::proxy_handler;
use amoeba::state::AppState;
use axum::{
    Router,
    routing::{any, post},
};
use serde_json::json;
use std::sync::Arc;
use tokio::net::TcpListener;

const SECRET: &str = "test-flow-guard-secret";

async fn serve(app: Router) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

struct Gateway {
    port: u16,
    state: Arc<AppState>,
    _dir: tempfile::TempDir,
}

async fn spawn() -> Gateway {
    // `/fail` answers 502, like an app that errored.
    let upstream = serve(
        Router::new()
            .route(
                "/fail",
                any(|| async { (axum::http::StatusCode::BAD_GATEWAY, "upstream down") }),
            )
            .fallback(any(|| async { "ok" })),
    )
    .await;
    let service = |flow: serde_json::Value| {
        json!({
            "placement": { "type": "vm", "ip": "127.0.0.1", "port": upstream, "cooldown_seconds": null },
            "container": { "image": "not-started-in-this-test" },
            "permissions": { "read": ["analyst"], "add": ["analyst"] },
            "flow": flow
        })
    };
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    std::fs::write(
        &catalog,
        json!({
            "version": 1,
            "machines": { "local": { "type": "vm", "drivers": ["docker"], "resources": {} } },
            "services": {
                "crawler": service(json!({"untrusted_input": true, "sends_out": true})),
                "finance-db": service(json!({"private_data": true})),
                "mailer": service(json!({"sends_out": true})),
                "pdf": service(json!({}))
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
    for name in ["crawler", "finance-db", "mailer", "pdf"] {
        state.set_app_state(name, Arc::new(AppLifecycleState::ready()));
    }
    let port = serve(
        Router::new()
            .route("/mcp", post(mcp_handler))
            .route("/v1/:service_name/*subpath", any(proxy_handler))
            .with_state(state.clone()),
    )
    .await;
    Gateway {
        port,
        state,
        _dir: dir,
    }
}

fn token(sub: &str) -> String {
    local_engine(SECRET)
        .issue_token(
            sub,
            Some("acme"),
            &["analyst".to_string()],
            std::time::Duration::from_secs(600),
        )
        .unwrap()
}

async fn get(port: u16, token: &str, service: &str) -> (u16, String, String) {
    get_path(port, token, service, "x").await
}

async fn get_path(port: u16, token: &str, service: &str, path: &str) -> (u16, String, String) {
    let res = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/v1/{service}/{path}"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    let reason = res
        .headers()
        .get("x-amoeba-rejection-reason")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    (status, reason, res.text().await.unwrap())
}

// @lat: [[gateway#Flow guard#Enforced in the proxy]]
#[tokio::test]
async fn the_call_that_would_complete_a_leak_is_refused() {
    let gw = spawn().await;
    let ana = token("ana");

    // Each step alone is fine, and unlabelled apps never count.
    assert_eq!(get(gw.port, &ana, "crawler").await.0, 200);
    assert_eq!(get(gw.port, &ana, "mailer").await.0, 200);
    assert_eq!(get(gw.port, &ana, "pdf").await.0, 200);
    assert_eq!(get(gw.port, &ana, "finance-db").await.0, 200);

    // Now the session holds both: sending out is refused, with the reason.
    let (status, reason, body) = get(gw.port, &ana, "mailer").await;
    assert_eq!(status, 403);
    assert_eq!(reason, "flow-blocked");
    assert!(
        body.contains("crawler") && body.contains("finance-db"),
        "{body}"
    );
    // Through /mcp the agent sees it as a tool error it can explain.
    let reply: serde_json::Value = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{}/mcp", gw.port))
        .bearer_auth(&ana)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"crawler","arguments":{"method":"GET","path":"/x"}}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply["result"]["isError"], true);
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("flow guard")
    );

    // Reading goes on; another user and a new token for the same user
    // behave as expected.
    assert_eq!(get(gw.port, &ana, "finance-db").await.0, 200);
    assert_eq!(get(gw.port, &token("bob"), "mailer").await.0, 200);
    assert_eq!(get(gw.port, &token("ana"), "mailer").await.0, 403);

    // An admin clearing the session lets it continue.
    assert!(gw.state.flow.clear("acme/ana"));
    assert_eq!(get(gw.port, &ana, "mailer").await.0, 200);
}

#[tokio::test]
async fn a_failed_read_does_not_count() {
    let gw = spawn().await;
    let ana = token("ana");
    // The crawler errored, so its content never reached the agent.
    assert_eq!(get_path(gw.port, &ana, "crawler", "fail").await.0, 502);
    assert_eq!(get(gw.port, &ana, "finance-db").await.0, 200);
    assert_eq!(get(gw.port, &ana, "mailer").await.0, 200);
}
