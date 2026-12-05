//! The zero-idle tool hub, end to end: search starts nothing, call_tool
//! wakes only the app it calls and keeps every proxy check.

use amoeba::apps::state::AppLifecycleState;
use amoeba::apps::tools::fingerprint;
use amoeba::auth::jwt::local_engine;
use amoeba::routing::hub;
use amoeba::routing::proxy::proxy_handler;
use amoeba::state::AppState;
use axum::{
    Json, Router,
    routing::{any, post},
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::TcpListener;

const SECRET: &str = "test-hub-secret";

async fn serve(app: Router) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

fn invoice_tools() -> Vec<Value> {
    vec![
        json!({"name":"search_invoices","description":"Find invoices by customer","inputSchema":{"type":"object"}}),
        json!({"name":"delete_invoice","description":"Delete an invoice","inputSchema":{"type":"object"}}),
    ]
}

fn browser_tools() -> Vec<Value> {
    vec![
        json!({"name":"open_page","description":"Open a web page and return its text","inputSchema":{"type":"object"}}),
    ]
}

/// A stateless MCP server that counts every request it gets.
fn mcp_app(hits: Arc<AtomicUsize>) -> Router {
    Router::new().route(
        "/mcp",
        post(move |Json(req): Json<Value>| {
            let hits = hits.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let id = req["id"].clone();
                let result = match req["method"].as_str().unwrap_or_default() {
                    "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"finance","version":"1"}}),
                    "tools/call" => json!({"content":[{"type":"text","text":format!("ran {}", req["params"]["name"].as_str().unwrap_or(""))}]}),
                    _ => json!({}),
                };
                Json(json!({"jsonrpc":"2.0","id":id,"result":result}))
            }
        }),
    )
}

fn pins(tools: &[Value]) -> Value {
    let approved: serde_json::Map<String, Value> = tools
        .iter()
        .map(|t| {
            (
                t["name"].as_str().unwrap().to_string(),
                json!(fingerprint(t)),
            )
        })
        .collect();
    json!({ "approved": approved })
}

struct Hub {
    port: u16,
    state: Arc<AppState>,
    hits: Arc<AtomicUsize>,
    _dir: tempfile::TempDir,
}

async fn spawn() -> Hub {
    unsafe { std::env::set_var("AMOEBA_READINESS_TIMEOUT_MS", "200") };
    let hits = Arc::new(AtomicUsize::new(0));
    let upstream = serve(mcp_app(hits.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    std::fs::write(
        &catalog,
        json!({
            "version": 1,
            "machines": { "local": { "type": "vm", "drivers": ["docker"], "resources": {} } },
            "services": {
                // Running (always on), reachable.
                "finance-db": {
                    "placement": { "type": "vm", "ip": "127.0.0.1", "port": upstream, "cooldown_seconds": null },
                    "container": { "image": "not-started-in-this-test" },
                    "interface": { "type": "mcp", "path": "/mcp" },
                    "permissions": { "add": ["analyst", "admin"], "tool:delete_invoice": ["admin"] },
                    "tools": pins(&invoice_tools())
                },
                // Asleep: scale-to-zero, and its image cannot start here.
                "browser": {
                    "placement": { "type": "vm", "ip": "127.0.0.1", "port": 1, "cooldown_seconds": 60 },
                    "container": { "image": "not-started-in-this-test" },
                    "interface": { "type": "mcp", "path": "/mcp" },
                    "permissions": { "add": ["analyst"] },
                    "tools": pins(&browser_tools())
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
    for name in ["finance-db", "browser"] {
        state.set_app_state(name, Arc::new(AppLifecycleState::ready()));
    }
    // What pinning recorded when these apps last ran.
    state.tool_index.update("finance-db", &invoice_tools());
    state.tool_index.update("browser", &browser_tools());
    let port = serve(
        Router::new()
            .route(hub::HUB_PATH, post(hub::handle))
            .route("/v1/:service_name/*subpath", any(proxy_handler))
            .with_state(state.clone()),
    )
    .await;
    Hub {
        port,
        state,
        hits,
        _dir: dir,
    }
}

async fn rpc(port: u16, roles: &[&str], method: &str, params: Value) -> Value {
    let token = local_engine(SECRET)
        .issue_token(
            "alice",
            None,
            &roles.iter().map(|r| r.to_string()).collect::<Vec<_>>(),
            std::time::Duration::from_secs(600),
        )
        .unwrap();
    reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}{}", hub::HUB_PATH))
        .bearer_auth(token)
        .json(&json!({"jsonrpc":"2.0","id":7,"method":method,"params":params}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

fn tool_names(result: &Value) -> Vec<String> {
    result["result"]["structuredContent"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            format!(
                "{}/{}",
                t["service"].as_str().unwrap(),
                t["tool"].as_str().unwrap()
            )
        })
        .collect()
}

// @lat: [[gateway#Zero-idle tool hub]]
#[tokio::test]
async fn search_starts_nothing_and_call_tool_keeps_the_checks() {
    let hub = spawn().await;

    let init = rpc(
        hub.port,
        &["analyst"],
        "initialize",
        json!({"protocolVersion":"2025-06-18"}),
    )
    .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "amoeba-hub");
    let list = rpc(hub.port, &["analyst"], "tools/list", json!({})).await;
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 2);

    // Search across both apps: nothing is called, nothing is started.
    let all = rpc(
        hub.port,
        &["analyst"],
        "tools/call",
        json!({"name":"search_tools","arguments":{"query":""}}),
    )
    .await;
    assert_eq!(
        tool_names(&all),
        ["browser/open_page", "finance-db/search_invoices"]
    );
    let pages = rpc(
        hub.port,
        &["analyst"],
        "tools/call",
        json!({"name":"search_tools","arguments":{"query":"web page"}}),
    )
    .await;
    assert_eq!(tool_names(&pages)[0], "browser/open_page");
    assert_eq!(
        pages["result"]["structuredContent"]["tools"][0]["awake"],
        json!(false)
    );
    assert_eq!(
        hub.hits.load(Ordering::SeqCst),
        0,
        "search never reaches an app"
    );
    assert_ne!(
        hub.state.runtime_states.load()["browser"].is_running(),
        Some(true),
        "the sleeping app stays asleep"
    );

    // call_tool goes through the proxy: allowed tool runs.
    let ran = rpc(
        hub.port,
        &["analyst"],
        "tools/call",
        json!({"name":"call_tool","arguments":{
        "service":"finance-db","tool":"search_invoices","arguments":{"customer":"acme"}}}),
    )
    .await;
    assert_eq!(ran["result"]["content"][0]["text"], "ran search_invoices");
    assert!(hub.hits.load(Ordering::SeqCst) >= 1);

    // ...and a tool the caller's roles do not allow is refused there.
    let denied = rpc(
        hub.port,
        &["analyst"],
        "tools/call",
        json!({"name":"call_tool","arguments":{
        "service":"finance-db","tool":"delete_invoice"}}),
    )
    .await;
    assert_eq!(denied["result"]["isError"], json!(true));
    assert!(
        denied["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("403")
    );

    // Calling the sleeping app tries to wake it (and fails in this test).
    let woke = rpc(
        hub.port,
        &["analyst"],
        "tools/call",
        json!({"name":"call_tool","arguments":{
        "service":"browser","tool":"open_page"}}),
    )
    .await;
    assert_eq!(woke["result"]["isError"], json!(true));
    assert!(
        woke["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("driver-start-failed")
    );
}

#[tokio::test]
async fn the_hub_needs_a_token() {
    let hub = spawn().await;
    let res = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{}{}", hub.port, hub::HUB_PATH))
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);
    assert!(
        res.headers()["www-authenticate"]
            .to_str()
            .unwrap()
            .contains("/.well-known/oauth-protected-resource/mcp/hub")
    );
}

#[tokio::test]
async fn the_hub_refuses_a_foreign_origin() {
    let hub = spawn().await;
    let token = local_engine(SECRET)
        .issue_token(
            "alice",
            None,
            &["analyst".to_string()],
            std::time::Duration::from_secs(600),
        )
        .unwrap();
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{}{}", hub.port, hub::HUB_PATH);
    for (origin, status) in [
        ("http://evil.example.com", 403),
        ("http://localhost:6274", 200),
    ] {
        let res = client
            .post(&url)
            .bearer_auth(&token)
            .header("origin", origin)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), status, "{origin}");
    }
}

/// A 2026-07-28 request: no handshake, `_meta` and mirrored headers on each.
async fn modern(port: u16, method: &str, mut params: Value) -> (u16, Value) {
    let token = local_engine(SECRET)
        .issue_token(
            "alice",
            None,
            &["analyst".to_string()],
            std::time::Duration::from_secs(600),
        )
        .unwrap();
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    let mut req = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}{}", hub::HUB_PATH))
        .bearer_auth(token)
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", method);
    if let Some(name) = params.get("name").and_then(Value::as_str) {
        req = req.header("mcp-name", name);
    }
    let res = req
        .json(&json!({"jsonrpc":"2.0","id":9,"method":method,"params":params}))
        .send()
        .await
        .unwrap();
    (res.status().as_u16(), res.json().await.unwrap())
}

// @lat: [[gateway#MCP protocol revisions]]
#[tokio::test]
async fn a_2026_client_needs_no_handshake_and_search_still_starts_nothing() {
    let hub = spawn().await;

    let (status, discover) = modern(hub.port, "server/discover", json!({})).await;
    assert_eq!(status, 200);
    let result = &discover["result"];
    assert_eq!(result["supportedVersions"][0], "2026-07-28");
    assert_eq!(
        result["capabilities"]["tools"],
        json!({"listChanged": false})
    );
    assert_eq!(result["resultType"], "complete");
    assert_eq!(result["cacheScope"], "public");
    assert_eq!(
        result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "amoeba-hub"
    );

    let (_, list) = modern(hub.port, "tools/list", json!({})).await;
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 2);
    assert!(list["result"]["ttlMs"].as_u64().unwrap() > 0);

    let (_, found) = modern(
        hub.port,
        "tools/call",
        json!({"name":"search_tools","arguments":{"query":""}}),
    )
    .await;
    assert_eq!(found["result"]["resultType"], "complete");
    assert_eq!(
        hub.hits.load(Ordering::SeqCst),
        0,
        "search never reaches an app"
    );

    let (_, ran) = modern(
        hub.port,
        "tools/call",
        json!({"name":"call_tool","arguments":{
        "service":"finance-db","tool":"search_invoices","arguments":{"customer":"acme"}}}),
    )
    .await;
    assert_eq!(ran["result"]["content"][0]["text"], "ran search_invoices");
    assert_eq!(ran["result"]["resultType"], "complete");

    // The handshake is gone in 2026-07-28: 404 with -32601.
    let (status, init) = modern(hub.port, "initialize", json!({})).await;
    assert_eq!(status, 404);
    assert_eq!(init["error"]["code"], -32601);

    // State the hub never sealed is refused.
    let (_, forged) = modern(
        hub.port,
        "tools/call",
        json!({"name":"search_tools","arguments":{},"requestState":"forged"}),
    )
    .await;
    assert_eq!(forged["error"]["code"], -32602);

    // A handshake client on the same endpoint is answered as before.
    let init = rpc(
        hub.port,
        &["analyst"],
        "initialize",
        json!({"protocolVersion":"2026-07-28"}),
    )
    .await;
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    let list = rpc(hub.port, &["analyst"], "tools/list", json!({})).await;
    assert!(list["result"].get("resultType").is_none());
}
