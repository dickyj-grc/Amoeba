//! `/metrics` ([`amoeba::metering::metrics`]): fed from request records,
//! counted like the Activity summary, with bounded labels.
//!
//! The cold call runs through the real request-log middleware and proxy;
//! Docker is a fake Engine API on `tcp://` (via `DOCKER_HOST`), as in
//! `cold_start.rs`. The summary test feeds the same synthetic records to a
//! real SQLite ledger and to the metrics.

use amoeba::apps::state::AppLifecycleState;
use amoeba::apps::tools::fingerprint;
use amoeba::auth::jwt::local_engine;
use amoeba::ledger::{Ledger, LedgerSettings};
use amoeba::metering::metrics::{self, Extra, Metrics};
use amoeba::metering::request_log::{
    IdSource, McpCheck, McpReplies, Outcome, Record, Wake, WakeResult,
};
use amoeba::routing::proxy::proxy_handler;
use amoeba::state::AppState;
use axum::{
    Json, Router,
    extract::Request,
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{any, post},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

const SECRET: &str = "test-metrics-secret";

async fn serve(listener: TcpListener, app: Router) {
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap()
    });
}

async fn listen() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

/// Enough of the Docker Engine API for a create-and-start.
fn fake_docker() -> Router {
    Router::new().fallback(|req: Request| async move {
        let call = format!("{} {}", req.method(), req.uri().path());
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
    })
}

fn page_tool() -> Value {
    json!({"name":"open_page","description":"Open a page","inputSchema":{"type":"object"}})
}

/// An MCP app with one tool.
fn mcp_app() -> Router {
    Router::new().route(
        "/mcp",
        post(|Json(req): Json<Value>| async move {
            let result = match req["method"].as_str().unwrap_or_default() {
                "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"pages","version":"1"}}),
                "tools/list" => json!({"tools":[page_tool()]}),
                "tools/call" => json!({"content":[{"type":"text","text":"ran"}]}),
                _ => json!({}),
            };
            Json(json!({"jsonrpc":"2.0","id":req["id"].clone(),"result":result}))
        }),
    )
}

/// The value of the sample line starting with `prefix`, if any.
fn sample(text: &str, prefix: &str) -> Option<f64> {
    text.lines()
        .find(|l| l.starts_with(prefix))
        .and_then(|l| l.rsplit(' ').next())
        .and_then(|v| v.parse().ok())
}

// @lat: [[gateway#Metrics#A cold call shows its wake]]
#[tokio::test]
async fn a_cold_call_shows_a_wake_sample_and_its_mcp_duration() {
    let (docker, docker_port) = listen().await;
    serve(docker, fake_docker()).await;
    unsafe {
        std::env::set_var("DOCKER_HOST", format!("tcp://127.0.0.1:{docker_port}"));
        std::env::set_var("AMOEBA_READINESS_TIMEOUT_MS", "10000");
        std::env::remove_var("AMOEBA_SELF_CONTAINER");
    }
    // The app listens already; it is still asleep to the gateway, which
    // must start it first.
    let (app, app_port) = listen().await;
    serve(app, mcp_app()).await;

    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    std::fs::write(
        &catalog,
        json!({
            "version": 1,
            "machines": { "local": { "type": "vm", "drivers": ["docker"], "resources": {} } },
            "services": {
                "pages": {
                    "placement": { "type": "vm", "ip": "127.0.0.1", "port": app_port, "cooldown_seconds": 60 },
                    "container": { "image": "fake/pages" },
                    "interface": { "type": "mcp", "path": "/mcp" },
                    "permissions": { "add": ["analyst"] },
                    "tools": {"approved": {"open_page": fingerprint(&page_tool())}}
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
    state.set_app_state("pages", Arc::new(AppLifecycleState::ready()));
    let _ = state.metrics.set(Arc::new(Metrics::new()));
    let gateway = Router::new()
        .route("/v1/:service_name/*subpath", any(proxy_handler))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            amoeba::metering::request_log::request_record,
        ))
        .with_state(state.clone());
    let (listener, port) = listen().await;
    serve(listener, gateway).await;
    let (metrics_listener, metrics_port) = listen().await;
    serve(
        metrics_listener,
        metrics::router(state.clone(), Some("scrape-token-0123456789".into())),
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
    let client = reqwest::Client::new();
    let call = |tool: &'static str| {
        client
            .post(format!("http://127.0.0.1:{port}/v1/pages/mcp"))
            .bearer_auth(&token)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool,"arguments":{}}}))
            .send()
    };
    let res = call("open_page").await.unwrap();
    assert_eq!(res.status(), 200);
    let reply: Value = res.json().await.unwrap();
    assert_eq!(reply["result"]["content"][0]["text"], "ran", "{reply}");
    // A tool nobody approved: refused, and its name never becomes a label.
    let res = call("exfiltrate_everything").await.unwrap();
    assert_eq!(res.status(), 403);
    let _ = res.bytes().await;

    let scrape = format!("http://127.0.0.1:{metrics_port}/metrics");
    assert_eq!(client.get(&scrape).send().await.unwrap().status(), 401);
    let text = client
        .get(&scrape)
        .bearer_auth("scrape-token-0123456789")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    assert!(
        text.lines()
            .any(|l| l.starts_with("amoeba_wake_duration_seconds_bucket")
                && l.contains("service=\"pages\"")
                && l.contains("result=\"ok\"")),
        "{text}"
    );
    assert_eq!(
        sample(
            &text,
            "amoeba_wake_duration_seconds_count{service=\"pages\",result=\"ok\"}"
        ),
        Some(1.0),
        "{text}"
    );
    let mcp_count = text
        .lines()
        .find(|l| {
            l.starts_with("mcp_server_operation_duration_seconds_count")
                && l.contains("gen_ai_tool_name=\"open_page\"")
                && l.contains("mcp_method_name=\"tools/call\"")
                && l.contains("outcome=\"success\"")
        })
        .unwrap_or_else(|| panic!("no MCP duration count for open_page: {text}"));
    assert!(mcp_count.ends_with(" 1"), "{mcp_count}");
    assert!(text.contains("gen_ai_tool_name=\"_unapproved\""), "{text}");
    assert!(!text.contains("exfiltrate_everything"), "{text}");
    assert!(!text.contains("alice"), "no user labels: {text}");
    assert_eq!(sample(&text, "amoeba_apps_installed"), Some(1.0), "{text}");
    assert_eq!(sample(&text, "amoeba_apps_awake"), Some(1.0), "{text}");
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn record(n: u32, outcome: Outcome, reason: Option<&str>, replies: Option<McpReplies>) -> Record {
    Record {
        request_id: format!("req-{n}"),
        client_request_id: None,
        request_id_source: IdSource::Amoeba,
        at_ms: now_ms(),
        method: "POST".into(),
        route: "proxy",
        caller: Some("alice".into()),
        org: Some("org-a".into()),
        services: vec!["pages".into()],
        operation: Some("add".into()),
        tools: vec!["open_page".into()],
        status: match outcome {
            Outcome::Ok | Outcome::McpError => 200,
            Outcome::Rejected => 403,
            Outcome::AppError => 500,
            Outcome::Error => 502,
            Outcome::Incomplete => 0,
        },
        outcome,
        reason: reason.map(str::to_string),
        wake_ms: None,
        upstream_ms: Some(2),
        total_ms: 3,
        calls: 1,
        mcp_check: replies.map(|_| McpCheck::Checked),
        mcp_replies: replies,
        ledger: None,
        wake_id: None,
        wake_joined: None,
    }
}

// @lat: [[gateway#Metrics#Counts match the Activity summary]]
#[tokio::test]
async fn counts_per_outcome_equal_the_activity_summary() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(LedgerSettings {
        path: dir
            .path()
            .join("ledger.sqlite")
            .to_str()
            .unwrap()
            .to_string(),
        environment: "test-isolated".into(),
        data_class: "synthetic_test".into(),
        queue_capacity: 256,
        durable_wait_ms: 2000,
        idle_gap_ms: 1_800_000,
        allow_test_clock: false,
        allow_test_hooks: false,
        test_writer_delay_ms: 0,
    })
    .unwrap();
    let m = Metrics::new();
    let tool_err = McpReplies {
        batch: false,
        replies: 1,
        jsonrpc_errors: 0,
        tool_errors: 1,
    };
    let rpc_err = McpReplies {
        batch: false,
        replies: 1,
        jsonrpc_errors: 1,
        tool_errors: 0,
    };
    let mut records = Vec::new();
    for _ in 0..5 {
        records.push((Outcome::Ok, None, None));
    }
    for _ in 0..3 {
        records.push((Outcome::Rejected, Some("rate-limit"), None));
    }
    records.push((Outcome::Rejected, Some("role"), None));
    records.push((Outcome::McpError, Some("tool-error"), Some(tool_err)));
    records.push((Outcome::McpError, Some("tool-error"), Some(tool_err)));
    records.push((Outcome::McpError, Some("jsonrpc-error"), Some(rpc_err)));
    records.push((Outcome::AppError, None, None));
    records.push((Outcome::Error, Some("bad-gateway"), None));
    records.push((Outcome::Incomplete, None, None));
    let total = records.len();
    for (n, (outcome, reason, replies)) in records.into_iter().enumerate() {
        let r = record(n as u32, outcome, reason, replies);
        assert_eq!(
            ledger.record_request(n as u64 + 1, &r, Some("alice".into()), None),
            "queued"
        );
        m.observe(&r, &Extra::default(), |_| true);
    }
    ledger.shutdown();
    assert_eq!(ledger.admin_status()["http_requests"]["committed"], total);

    // The Activity summary for the window, by record outcome, mapped to
    // the metrics' outcome labels the same way the metrics map a record.
    let summary = ledger
        .activity_summary("org-a", now_ms() as i64 - 3_600_000, now_ms() as i64 + 1)
        .unwrap();
    let by_outcome = summary["requests"]["by_outcome"]
        .as_object()
        .unwrap()
        .clone();
    let mut expected: BTreeMap<&str, f64> = BTreeMap::new();
    for (outcome, count) in &by_outcome {
        let label = match outcome.as_str() {
            "ok" => "success",
            "rejected" => "rejected",
            "app_error" => "protocol_error",
            "error" | "incomplete" => "gateway_error",
            // The summary does not split MCP errors; the tool/protocol split
            // is checked below.
            "mcp_error" => "mcp_error",
            other => panic!("unknown outcome {other}"),
        };
        *expected.entry(label).or_default() += count.as_f64().unwrap();
    }

    // The same counts from `/metrics`, summed over reasons.
    let state = AppState::new(
        dir.path().join("none.json").to_str().unwrap(),
        "/nonexistent/users.json",
        Arc::new(local_engine(SECRET)),
        None,
    );
    let _ = state.ledger.set(ledger.clone());
    let text = m.render(&state);
    let mut got: BTreeMap<&str, f64> = BTreeMap::new();
    for line in text
        .lines()
        .filter(|l| l.starts_with("amoeba_requests_total{"))
    {
        let value: f64 = line.rsplit(' ').next().unwrap().parse().unwrap();
        let label = [
            "success",
            "rejected",
            "tool_error",
            "protocol_error",
            "gateway_error",
        ]
        .into_iter()
        .find(|o| line.contains(&format!("outcome=\"{o}\"")))
        .unwrap_or_else(|| panic!("an outcome outside the five: {line}"));
        *got.entry(label).or_default() += value;
    }
    let mcp_errors = got.get("tool_error").copied().unwrap_or(0.0);
    assert_eq!(mcp_errors, 2.0, "{text}");
    let protocol = got.remove("protocol_error").unwrap_or(0.0);
    got.remove("tool_error");
    // MCP errors: tool_error plus the JSON-RPC one in protocol_error.
    got.insert("mcp_error", mcp_errors + 1.0);
    got.insert("protocol_error", protocol - 1.0);
    expected.entry("protocol_error").or_default();
    assert_eq!(got, expected, "{text}");
    assert_eq!(got.values().sum::<f64>(), total as f64);
    assert_eq!(summary["requests"]["total"], total);
    assert!(text.contains("amoeba_ledger_queue_depth 0"), "{text}");
    assert!(text.contains("amoeba_ledger_gaps_total 0"), "{text}");
}

// @lat: [[gateway#Metrics#A joined wake is not counted again]]
#[tokio::test]
async fn only_the_request_that_began_a_wake_counts_it() {
    let m = Metrics::new();
    let wake = |service: &str, joined, result| Wake {
        service: service.into(),
        ms: 1500,
        joined,
        result,
    };
    let extra = Extra {
        mcp_method: None,
        wakes: vec![
            wake("slow", false, WakeResult::Pending),
            wake("shared", true, WakeResult::Ok),
        ],
    };
    m.observe(&record(1, Outcome::Ok, None, None), &extra, |_| true);
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::new(
        dir.path().join("none.json").to_str().unwrap(),
        "/nonexistent/users.json",
        Arc::new(local_engine(SECRET)),
        None,
    );
    let text = m.render(&state);
    assert_eq!(
        sample(
            &text,
            "amoeba_wake_duration_seconds_count{service=\"slow\",result=\"pending\"}"
        ),
        Some(1.0),
        "{text}"
    );
    assert!(!text.contains("shared"), "{text}");
}

// @lat: [[gateway#Metrics#Bounded labels]]
#[tokio::test]
async fn unapproved_tool_names_and_methods_never_become_labels() {
    let m = Metrics::new();
    let mut r = record(1, Outcome::Ok, None, None);
    r.tools = vec!["drop_all_tables".into()];
    let extra = Extra {
        mcp_method: Some("x/made-up".into()),
        wakes: Vec::new(),
    };
    m.observe(&r, &extra, |t| t == "open_page");
    r.tools = vec!["open_page".into()];
    m.observe(&r, &extra, |t| t == "open_page");
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::new(
        dir.path().join("none.json").to_str().unwrap(),
        "/nonexistent/users.json",
        Arc::new(local_engine(SECRET)),
        None,
    );
    let text = m.render(&state);
    assert!(!text.contains("drop_all_tables"), "{text}");
    assert!(!text.contains("made-up"), "{text}");
    assert!(text.contains("gen_ai_tool_name=\"open_page\""), "{text}");
    assert!(text.contains("gen_ai_tool_name=\"_unapproved\""), "{text}");
    assert!(text.contains("mcp_method_name=\"other\""), "{text}");
    for forbidden in ["alice", "org-a", "req-1"] {
        assert!(!text.contains(forbidden), "{forbidden} in {text}");
    }
}
