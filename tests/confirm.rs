//! Confirm before write, end to end: a risky call is put to the user
//! through MCP 2026-07-28 elicitation before its app is reached, runs once
//! after a yes, and is refused for clients that cannot be asked.

use amoeba::apps::state::AppLifecycleState;
use amoeba::auth::jwt::local_engine;
use amoeba::routing::confirm::Mode;
use amoeba::routing::hub;
use amoeba::routing::installed_mcp::mcp_handler;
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

const SECRET: &str = "test-confirm-secret";
const MODERN: &str = "2026-07-28";

async fn serve(app: Router) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

/// An HTTP app that counts every request it gets.
fn counting_app(hits: Arc<AtomicUsize>) -> Router {
    Router::new().fallback(any(move || {
        let hits = hits.clone();
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            "sent"
        }
    }))
}

/// A stateless MCP app that counts every request it gets.
fn mcp_app(hits: Arc<AtomicUsize>) -> Router {
    Router::new().route(
        "/mcp",
        post(move |Json(req): Json<Value>| {
            let hits = hits.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let result = match req["method"].as_str().unwrap_or_default() {
                    "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"bank","version":"1"}}),
                    "tools/call" => json!({"content":[{"type":"text","text":format!("ran {}", req["params"]["name"].as_str().unwrap_or(""))}]}),
                    _ => json!({}),
                };
                Json(json!({"jsonrpc":"2.0","id":req["id"],"result":result}))
            }
        }),
    )
}

struct Gateway {
    port: u16,
    state: Arc<AppState>,
    /// Requests that reached the mailer and the bank.
    mailer: Arc<AtomicUsize>,
    bank: Arc<AtomicUsize>,
    _dir: tempfile::TempDir,
}

async fn spawn() -> Gateway {
    unsafe { std::env::set_var("AMOEBA_READINESS_TIMEOUT_MS", "200") };
    let mailer = Arc::new(AtomicUsize::new(0));
    let bank = Arc::new(AtomicUsize::new(0));
    let plain = serve(counting_app(Arc::new(AtomicUsize::new(0)))).await;
    let mailer_port = serve(counting_app(mailer.clone())).await;
    let bank_port = serve(mcp_app(bank.clone())).await;
    let http = |port: u16, flow: Value| {
        json!({
            "placement": { "type": "vm", "ip": "127.0.0.1", "port": port, "cooldown_seconds": null },
            "container": { "image": "not-started-in-this-test" },
            "permissions": { "read": ["analyst"], "add": ["analyst"] },
            "flow": flow
        })
    };
    let mcp = |port: u16, cooldown: Value| {
        json!({
            "placement": { "type": "vm", "ip": "127.0.0.1", "port": port, "cooldown_seconds": cooldown },
            "container": { "image": "not-started-in-this-test" },
            "interface": { "type": "mcp", "path": "/mcp" },
            "permissions": { "add": ["analyst"] },
            "flow": { "tools": { "pay": { "confirm": true } } }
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
                "crawler": http(plain, json!({"untrusted_input": true})),
                "finance-db": http(plain, json!({"private_data": true})),
                "mailer": http(mailer_port, json!({"sends_out": true})),
                // Always on and reachable.
                "bank": mcp(bank_port, Value::Null),
                // Asleep: scale-to-zero, and its image cannot start here.
                "vault": mcp(1, json!(60))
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
    state.confirm.set_mode(Mode::Ask);
    for name in ["crawler", "finance-db", "mailer", "bank", "vault"] {
        state.set_app_state(name, Arc::new(AppLifecycleState::ready()));
    }
    let port = serve(
        Router::new()
            .route("/mcp", post(mcp_handler))
            .route(hub::HUB_PATH, post(hub::handle))
            .route("/v1/:service_name/*subpath", any(proxy_handler))
            .with_state(state.clone()),
    )
    .await;
    Gateway {
        port,
        state,
        mailer,
        bank,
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

/// A 2026-07-28 `tools/call` on `path` (`/mcp` or `/mcp/hub`), with the
/// given client capabilities and any retry fields merged into `params`.
async fn modern_call(gw: &Gateway, path: &str, capabilities: Value, mut params: Value) -> Value {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": MODERN,
        "io.modelcontextprotocol/clientCapabilities": capabilities
    });
    let name = params["name"].as_str().unwrap().to_string();
    reqwest::Client::new()
        .post(format!("http://127.0.0.1:{}{path}", gw.port))
        .bearer_auth(token("ana"))
        .header("mcp-protocol-version", MODERN)
        .header("mcp-method", "tools/call")
        .header("mcp-name", name)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":params}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

fn elicit() -> Value {
    json!({"elicitation": {}})
}

/// The retry of `params` after `asked`, answering the form with `reply`.
fn retry(params: &Value, asked: &Value, reply: Value) -> Value {
    let mut params = params.clone();
    params["requestState"] = asked["result"]["requestState"].clone();
    params["inputResponses"] = json!({"confirm": reply});
    params
}

fn yes() -> Value {
    json!({"action": "accept", "content": {"confirm": true}})
}

fn text(reply: &Value) -> String {
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn outcomes(gw: &Gateway) -> Vec<&'static str> {
    gw.state
        .flow
        .snapshot()
        .1
        .iter()
        .map(|e| e.outcome)
        .collect()
}

/// Reads untrusted content, then private data, as `ana`.
async fn read_both(gw: &Gateway) {
    for service in ["crawler", "finance-db"] {
        let status = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{}/v1/{service}/x", gw.port))
            .bearer_auth(token("ana"))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, 200);
    }
}

// @lat: [[gateway#Confirm before write#Asking a capable client]]
#[tokio::test]
async fn a_marked_tool_is_asked_about_and_runs_once_after_yes() {
    let gw = spawn().await;
    let params = json!({"name": "call_tool", "arguments": {
        "service": "bank", "tool": "pay", "arguments": {"amount": 120, "to": "acme"}}});

    let asked = modern_call(&gw, hub::HUB_PATH, elicit(), params.clone()).await;
    let result = &asked["result"];
    assert_eq!(result["resultType"], "input_required", "{asked}");
    let form = &result["inputRequests"]["confirm"];
    assert_eq!(form["method"], "elicitation/create");
    let message = form["params"]["message"].as_str().unwrap();
    assert!(
        message.contains("'pay' on 'bank'") && message.contains("120"),
        "{message}"
    );
    assert!(message.contains("confirmation"), "{message}");
    assert_eq!(gw.bank.load(Ordering::SeqCst), 0, "nothing reached the app");

    let ran = modern_call(&gw, hub::HUB_PATH, elicit(), retry(&params, &asked, yes())).await;
    assert_eq!(text(&ran), "ran pay", "{ran}");
    assert_eq!(ran["result"]["resultType"], "complete");
    assert!(gw.bank.load(Ordering::SeqCst) > 0);
    assert_eq!(outcomes(&gw), ["asked", "confirmed"]);

    // The confirmation covered that one call: replaying it is refused,
    // and calling again asks again.
    let replayed = modern_call(&gw, hub::HUB_PATH, elicit(), retry(&params, &asked, yes())).await;
    assert_eq!(replayed["error"]["code"], -32602, "{replayed}");
    let again = modern_call(&gw, hub::HUB_PATH, elicit(), params).await;
    assert_eq!(again["result"]["resultType"], "input_required");

    // GET /admin/flow shows the mode and approver.
    let status = gw.state.confirm.status();
    assert_eq!(status.mode, Mode::Ask);
    assert_eq!(status.approver, "self");
}

// @lat: [[gateway#Confirm before write#What is risky]]
#[tokio::test]
async fn a_flow_guard_refusal_becomes_a_question_and_a_decline_stops_it() {
    let gw = spawn().await;
    read_both(&gw).await;
    let params = json!({"name": "mailer", "arguments": {"method": "POST", "path": "/send", "body": {"to": "x@example.com"}}});

    let asked = modern_call(&gw, "/mcp", elicit(), params.clone()).await;
    assert_eq!(asked["result"]["resultType"], "input_required", "{asked}");
    let message = asked["result"]["inputRequests"]["confirm"]["params"]["message"]
        .as_str()
        .unwrap();
    assert!(
        message.contains("crawler") && message.contains("finance-db"),
        "the form names both earlier sources: {message}"
    );

    let declined = modern_call(
        &gw,
        "/mcp",
        elicit(),
        retry(&params, &asked, json!({"action": "decline"})),
    )
    .await;
    assert_eq!(declined["result"]["isError"], true, "{declined}");
    assert!(text(&declined).contains("declined"));
    assert_eq!(
        gw.mailer.load(Ordering::SeqCst),
        0,
        "a decline sends nothing"
    );

    // Cancelling, or accepting without ticking the box, is a decline too.
    for reply in [
        json!({"action": "cancel"}),
        json!({"action": "accept", "content": {"confirm": false}}),
    ] {
        let asked = modern_call(&gw, "/mcp", elicit(), params.clone()).await;
        let no = modern_call(&gw, "/mcp", elicit(), retry(&params, &asked, reply)).await;
        assert_eq!(no["result"]["isError"], true, "{no}");
    }
    assert_eq!(gw.mailer.load(Ordering::SeqCst), 0);

    // A yes lets this one call past the flow guard.
    let asked = modern_call(&gw, "/mcp", elicit(), params.clone()).await;
    let sent = modern_call(&gw, "/mcp", elicit(), retry(&params, &asked, yes())).await;
    assert!(text(&sent).contains("sent"), "{sent}");
    assert_eq!(gw.mailer.load(Ordering::SeqCst), 1);

    let events = gw.state.flow.snapshot().1;
    let declined = events.iter().find(|e| e.outcome == "declined").unwrap();
    assert_eq!(declined.reason, "flow");
    assert_eq!(declined.untrusted_from, "");
    assert!(events.iter().any(|e| e.outcome == "confirmed"));
    let asked = events.iter().find(|e| e.outcome == "asked").unwrap();
    assert_eq!(
        (asked.untrusted_from.as_str(), asked.private_from.as_str()),
        ("crawler", "finance-db")
    );
}

// @lat: [[gateway#Confirm before write#Single use and short lived]]
#[tokio::test]
async fn a_tampered_or_borrowed_request_state_is_refused() {
    let gw = spawn().await;
    let params = json!({"name": "bank__pay", "arguments": {"amount": 5}});
    let asked = modern_call(&gw, "/mcp", elicit(), params.clone()).await;
    assert_eq!(asked["result"]["resultType"], "input_required", "{asked}");

    let mut tampered = retry(&params, &asked, yes());
    let state = tampered["requestState"].as_str().unwrap().to_string();
    tampered["requestState"] = json!(format!("x{state}"));
    let reply = modern_call(&gw, "/mcp", elicit(), tampered).await;
    assert_eq!(reply["error"]["code"], -32602);

    // The same state on another call (a bigger amount) is refused.
    let mut other = retry(&params, &asked, yes());
    other["arguments"]["amount"] = json!(5000);
    let reply = modern_call(&gw, "/mcp", elicit(), other).await;
    assert_eq!(reply["error"]["code"], -32602);

    // No answer to the form is a protocol error, not a yes.
    let mut unanswered = retry(&params, &asked, yes());
    unanswered["inputResponses"] = json!({});
    let reply = modern_call(&gw, "/mcp", elicit(), unanswered).await;
    assert_eq!(reply["error"]["code"], -32602);
    assert_eq!(gw.bank.load(Ordering::SeqCst), 0);

    // The real retry still works once.
    let ran = modern_call(&gw, "/mcp", elicit(), retry(&params, &asked, yes())).await;
    assert_eq!(text(&ran), "ran pay", "{ran}");
}

// @lat: [[gateway#Confirm before write#Clients that cannot be asked]]
#[tokio::test]
async fn a_client_that_cannot_be_asked_is_refused_as_before() {
    let gw = spawn().await;
    read_both(&gw).await;

    // A handshake-era client.
    let legacy: Value = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{}/mcp", gw.port))
        .bearer_auth(token("ana"))
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"mailer","arguments":{"method":"POST","path":"/send"}}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(legacy["result"]["isError"], true);
    let message = text(&legacy);
    assert!(
        message.contains("flow guard") && message.contains("cannot be asked"),
        "{message}"
    );

    // A 2026-07-28 client without elicitation.
    let no_form = modern_call(
        &gw,
        hub::HUB_PATH,
        json!({}),
        json!({"name": "call_tool", "arguments": {"service": "bank", "tool": "pay"}}),
    )
    .await;
    assert_eq!(no_form["result"]["isError"], true, "{no_form}");
    assert!(text(&no_form).contains("elicitation"));

    // Plain HTTP to a marked tool.
    let res = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{}/v1/bank/mcp", gw.port))
        .bearer_auth(token("ana"))
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"pay","arguments":{}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 403);
    assert_eq!(
        res.headers()["x-amoeba-rejection-reason"],
        "confirmation-required"
    );

    // AMOEBA_CONFIRM=refuse: even a capable client is refused.
    gw.state.confirm.set_mode(Mode::Refuse);
    let refused = modern_call(
        &gw,
        "/mcp",
        elicit(),
        json!({"name": "mailer", "arguments": {"method": "POST", "path": "/send"}}),
    )
    .await;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(text(&refused).contains("AMOEBA_CONFIRM=refuse"));

    assert_eq!(gw.mailer.load(Ordering::SeqCst), 0);
    assert_eq!(gw.bank.load(Ordering::SeqCst), 0);
    let events = gw.state.flow.snapshot().1;
    assert!(events.iter().all(|e| e.outcome == "blocked"), "{events:?}");
    assert!(events.iter().any(|e| e.reason == "confirm"));
    assert!(events.iter().any(|e| e.reason == "flow"));
}

// @lat: [[gateway#Confirm before write#Before the app wakes]]
#[tokio::test]
async fn no_app_starts_before_the_user_confirms() {
    let gw = spawn().await;
    let params = json!({"name": "call_tool", "arguments": {"service": "vault", "tool": "pay"}});
    let activated = || {
        gw.state
            .runtime_states
            .load()
            .get("vault")
            .map(|r| r.has_activated.load(Ordering::Relaxed))
            .unwrap_or(false)
    };

    let asked = modern_call(&gw, hub::HUB_PATH, elicit(), params.clone()).await;
    assert_eq!(asked["result"]["resultType"], "input_required", "{asked}");
    assert!(!activated(), "asking never reaches the proxy's wake path");

    let declined = modern_call(
        &gw,
        hub::HUB_PATH,
        elicit(),
        retry(&params, &asked, json!({"action": "decline"})),
    )
    .await;
    assert_eq!(declined["result"]["isError"], true);
    assert!(!activated(), "a declined call wakes nothing");

    // After a yes the gateway wakes the app (which cannot start here).
    let asked = modern_call(&gw, hub::HUB_PATH, elicit(), params.clone()).await;
    let woke = modern_call(&gw, hub::HUB_PATH, elicit(), retry(&params, &asked, yes())).await;
    assert!(text(&woke).contains("driver-start-failed"), "{woke}");
    assert!(activated());
}
