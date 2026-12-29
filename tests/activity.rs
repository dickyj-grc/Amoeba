//! The Activity read API (`/admin/activity/*`).
//!
//! In-process tests against a real SQLite ledger seeded with synthetic rows
//! (data class `synthetic_test`); no gateway traffic is claimed. Two tenants,
//! `org-a` and `org-b`, share one store so every read can be checked for
//! leaks of the other's records, identities, request IDs and counters.

use amoeba::auth::JwtEngine;
use amoeba::auth::jwt::local_engine;
use amoeba::auth::middleware::{require_admin_role, unified_auth_middleware};
use amoeba::ledger::{Ledger, LedgerSettings};
use amoeba::routing::ledger_routes;
use amoeba::state::AppState;
use axum::routing::get;
use axum::{Router, middleware};
use rusqlite::params;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

const SECRET: &str = "activity-test-secret";
const HOUR: i64 = 3_600_000;
/// Org-a request rows that only page through (outcome `ok`, one tool).
const FILLER: i64 = 2_100;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn settings(dir: &std::path::Path) -> LedgerSettings {
    LedgerSettings {
        path: dir.join("ledger.sqlite").to_str().unwrap().to_string(),
        environment: "test-isolated".into(),
        data_class: "synthetic_test".into(),
        queue_capacity: 64,
        durable_wait_ms: 2000,
        idle_gap_ms: 1_800_000,
        allow_test_clock: false,
        allow_test_hooks: false,
        test_writer_delay_ms: 0,
    }
}

/// A request row; `seq` order is insertion order.
#[allow(clippy::too_many_arguments)]
fn request(
    c: &rusqlite::Connection,
    n: i64,
    id: &str,
    org: Option<&str>,
    at: i64,
    route: &str,
    method: &str,
    services: &str,
    tools: &str,
    outcome: &str,
    status: i64,
    upstream: Option<i64>,
    calls: i64,
    check: Option<&str>,
    tool_errors: Option<i64>,
) {
    c.execute(
        "INSERT INTO http_requests (instance_id, record_seq, request_id, request_id_source, occurred_at_ms,
            time_trust, method, route, caller, org_id, sub, services, tools, status, outcome, wake_ms,
            upstream_ms, total_ms, calls, mcp_check, mcp_tool_errors, environment, data_class)
         VALUES ('seed', ?1, ?2, 'amoeba', ?3, 'witnessed', ?4, ?5, ?6, ?6, ?7, ?8, ?9, ?10, ?11, NULL,
            ?12, coalesce(?12, 0) + 2, ?13, ?14, ?15, 'test', 'synthetic_test')",
        params![
            n,
            id,
            at,
            method,
            route,
            org,
            org.map(|o| format!("user-{o}")),
            services,
            tools,
            status,
            outcome,
            upstream,
            calls,
            check,
            tool_errors
        ],
    )
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn event(
    c: &rusqlite::Connection,
    n: i64,
    kind: &str,
    org: Option<&str>,
    at: i64,
    tool: Option<(&str, &str, &str)>,
    request_id: Option<&str>,
    gap: Option<(&str, i64)>,
) {
    c.execute(
        "INSERT INTO ledger_events (event_id, kind, instance_id, request_id, org_id, sub, occurred_at_ms,
            time_trust, service, tool, outcome, reason, gap_count, gap_from_ms, gap_to_ms, content_trust,
            environment, data_class)
         VALUES (?1, ?2, 'seed', ?3, ?4, ?5, ?6, 'witnessed', ?7, ?8, ?9, ?10, ?11, ?12, ?6, 'witnessed',
            'test', 'synthetic_test')",
        params![
            format!("seed-{n}"),
            kind,
            request_id,
            org,
            org.map(|o| format!("user-{o}")),
            at,
            tool.map(|t| t.0),
            tool.map(|t| t.1),
            tool.map(|t| t.2),
            gap.map(|g| g.0),
            gap.map(|g| g.1),
            gap.map(|_| at - 1000),
        ],
    )
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn lifecycle(
    c: &rusqlite::Connection,
    n: i64,
    app: &str,
    orgs: &str,
    at: i64,
    phase: &str,
    op: &str,
    took: Option<i64>,
    request: Option<(&str, &str)>,
) {
    c.execute(
        "INSERT INTO app_lifecycle_events (instance_id, instance_seq, occurred_at_ms, time_trust, app, orgs,
            kind, phase, operation_id, cause, duration_ms, request_id, request_org, environment, data_class)
         VALUES ('seed', ?1, ?2, 'witnessed', ?3, ?4, 'app.wake', ?5, ?6, 'request', ?7, ?8, ?9, 'test',
            'synthetic_test')",
        params![n, at, app, orgs, phase, op, took, request.map(|r| r.0), request.map(|r| r.1)],
    )
    .unwrap();
}

/// The seeded store, written as schema `version` before the ledger opens it.
fn seed(path: &str, version: i64) -> i64 {
    let now = now_ms();
    let c = rusqlite::Connection::open(path).unwrap();
    c.execute_batch(&amoeba::ledger::schema_sql(version).unwrap())
        .unwrap();
    c.execute_batch("BEGIN").unwrap();
    let hub = |n: i64,
               id: &str,
               at: i64,
               outcome: &str,
               upstream: Option<i64>,
               check: Option<&str>,
               errs: Option<i64>| {
        request(
            &c,
            n,
            id,
            Some("org-a"),
            at,
            "hub",
            "POST",
            r#"["stub"]"#,
            r#"["echo"]"#,
            outcome,
            200,
            upstream,
            1,
            check,
            errs,
        )
    };
    // Oldest first. One old error, outside a one-hour window.
    request(
        &c,
        1,
        "a-old",
        Some("org-a"),
        now - 3 * HOUR,
        "proxy",
        "GET",
        r#"["stub"]"#,
        "[]",
        "error",
        502,
        None,
        1,
        None,
        None,
    );
    // One incomplete record, then many newer rows: a page must look past
    // its bounded window to find it.
    request(
        &c,
        2,
        "a-incomplete",
        Some("org-a"),
        now - 50 * 60_000,
        "proxy",
        "POST",
        r#"["stub"]"#,
        "[]",
        "incomplete",
        0,
        None,
        1,
        Some("incomplete"),
        None,
    );
    for i in 0..FILLER {
        hub(
            100 + i,
            &format!("a-fill-{i}"),
            now - 40 * 60_000 + i,
            "ok",
            Some(5),
            Some("checked"),
            Some(0),
        );
    }
    let base = now - 10 * 60_000;
    hub(10, "a-ok", base, "ok", Some(10), Some("checked"), Some(0));
    // HTTP 200 whose MCP reply was a stream: not inspected, not a success.
    hub(
        11,
        "a-stream",
        base + 1,
        "ok",
        Some(50),
        Some("stream"),
        None,
    );
    hub(
        12,
        "a-tool-error",
        base + 2,
        "mcp_error",
        Some(30),
        Some("checked"),
        Some(1),
    );
    request(
        &c,
        13,
        "a-two-tools",
        Some("org-a"),
        base + 3,
        "hub",
        "POST",
        r#"["stub"]"#,
        r#"["echo","add"]"#,
        "ok",
        200,
        Some(70),
        2,
        Some("checked"),
        Some(0),
    );
    request(
        &c,
        14,
        "a-console",
        Some("org-a"),
        base + 4,
        "admin",
        "GET",
        "[]",
        "[]",
        "ok",
        200,
        None,
        1,
        None,
        None,
    );
    // A reused request ID: twice in org-a, once in org-b, once unattributed.
    hub(
        15,
        "dup-id",
        base + 5,
        "ok",
        Some(8),
        Some("checked"),
        Some(0),
    );
    hub(
        16,
        "dup-id",
        base + 6,
        "ok",
        Some(9),
        Some("checked"),
        Some(0),
    );
    request(
        &c,
        17,
        "dup-id",
        Some("org-b"),
        base + 7,
        "hub",
        "POST",
        r#"["bapp"]"#,
        r#"["secret_b"]"#,
        "ok",
        200,
        Some(1),
        1,
        Some("checked"),
        Some(0),
    );
    request(
        &c,
        18,
        "dup-id",
        None,
        base + 8,
        "proxy",
        "GET",
        r#"["bapp"]"#,
        "[]",
        "rejected",
        401,
        None,
        0,
        None,
        None,
    );
    request(
        &c,
        19,
        "b-only",
        Some("org-b"),
        base + 9,
        "proxy",
        "GET",
        r#"["bapp"]"#,
        "[]",
        "ok",
        200,
        Some(1),
        1,
        None,
        None,
    );

    // Hub tool calls: one count per witnessed call.
    let calls = [
        ("org-a", "echo", "ok", Some("dup-id")),
        ("org-a", "echo", "ok", None),
        ("org-a", "echo", "tool_error", None),
        ("org-a", "add", "upstream_rpc_error", None),
        ("org-a", "add", "gateway_refused", None),
        ("org-b", "secret_b", "tool_error", Some("dup-id")),
        ("org-b", "secret_b", "tool_error", None),
    ];
    for (i, (org, tool, outcome, rid)) in calls.iter().enumerate() {
        let svc = if *org == "org-a" { "stub" } else { "bapp" };
        event(
            &c,
            i as i64,
            "tool_call",
            Some(org),
            base + i as i64,
            Some((svc, tool, outcome)),
            *rid,
            None,
        );
    }
    event(
        &c,
        50,
        "ledger.gap",
        Some("org-a"),
        base,
        None,
        None,
        Some(("queue_full", 3)),
    );
    event(
        &c,
        51,
        "ledger.gap",
        Some("org-b"),
        base,
        None,
        None,
        Some(("queue_full", 7)),
    );
    event(
        &c,
        52,
        "ledger.request_gap",
        None,
        base,
        None,
        None,
        Some(("queue_full", 9)),
    );

    // Wakes: org-a's app, org-b's app, and an app shared by all.
    let a = r#"["org-a"]"#;
    lifecycle(
        &c,
        1,
        "stub",
        a,
        base,
        "requested",
        "w1",
        None,
        Some(("dup-id", "org-a")),
    );
    lifecycle(
        &c,
        2,
        "stub",
        a,
        base + 800,
        "completed",
        "w1",
        Some(800),
        None,
    );
    lifecycle(
        &c,
        3,
        "stub",
        a,
        base + 900,
        "requested",
        "w2",
        None,
        Some(("a-ok", "org-a")),
    );
    lifecycle(
        &c,
        4,
        "bapp",
        r#"["org-b"]"#,
        base + 1000,
        "requested",
        "w3",
        None,
        Some(("b-only", "org-b")),
    );
    lifecycle(
        &c,
        5,
        "bapp",
        r#"["org-b"]"#,
        base + 1100,
        "completed",
        "w3",
        Some(100),
        None,
    );
    lifecycle(
        &c,
        6,
        "shared",
        "[]",
        base + 1200,
        "requested",
        "w4",
        None,
        Some(("b-secret", "org-b")),
    );
    lifecycle(
        &c,
        7,
        "shared",
        "[]",
        base + 1300,
        "failed",
        "w4",
        Some(40),
        None,
    );
    c.execute_batch("COMMIT").unwrap();
    c.pragma_update(None, "user_version", version).unwrap();
    now
}

struct Gw {
    port: u16,
    engine: Arc<JwtEngine>,
    _dir: tempfile::TempDir,
}

async fn spawn(with_ledger: bool) -> Gw {
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    std::fs::write(
        &catalog,
        json!({"version": 1, "machines": {}, "services": {}}).to_string(),
    )
    .unwrap();
    let engine = Arc::new(local_engine(SECRET));
    let state = AppState::new(
        catalog.to_str().unwrap(),
        "/nonexistent/users.json",
        engine.clone(),
        None,
    );
    if with_ledger {
        let s = settings(dir.path());
        seed(&s.path, amoeba::ledger::SCHEMA_VERSION);
        let l = Ledger::open(s).unwrap();
        assert!(state.ledger.set(l).is_ok());
    }
    let admin = Router::new()
        .route("/activity/requests", get(ledger_routes::activity_requests))
        .route("/activity/request", get(ledger_routes::activity_request))
        .route(
            "/activity/lifecycle",
            get(ledger_routes::activity_lifecycle),
        )
        .route("/activity/summary", get(ledger_routes::activity_summary))
        .route_layer(middleware::from_fn(require_admin_role))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            unified_auth_middleware,
        ));
    let app = Router::new().nest("/admin", admin).with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Gw {
        port,
        engine,
        _dir: dir,
    }
}

impl Gw {
    fn admin(&self, org: Option<&str>) -> String {
        self.engine
            .issue_token(
                "root",
                org,
                &["admin".to_string()],
                Duration::from_secs(600),
            )
            .unwrap()
    }

    async fn get(&self, token: Option<&str>, path: &str) -> (u16, Value) {
        let mut req = reqwest::Client::new().get(format!("http://127.0.0.1:{}{path}", self.port));
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn ok(&self, token: &str, path: &str) -> Value {
        let (status, body) = self.get(Some(token), path).await;
        assert_eq!(status, 200, "{path}: {body}");
        // Nothing of org-b reaches an org-a reader, in any field.
        let text = body.to_string();
        for leak in [
            "org-b",
            "user-org-b",
            "b-only",
            "b-secret",
            "secret_b",
            "bapp",
        ] {
            assert!(!text.contains(leak), "{path} leaked {leak}: {text}");
        }
        body
    }

    /// Every item of a list, following `next_before` to the end.
    async fn all(&self, token: &str, path: &str, limit: usize) -> (Vec<Value>, usize) {
        let (mut items, mut pages, mut before) = (Vec::new(), 0, None::<i64>);
        loop {
            let sep = if path.contains('?') { '&' } else { '?' };
            let cursor = before.map(|b| format!("&before={b}")).unwrap_or_default();
            let page = self
                .ok(token, &format!("{path}{sep}limit={limit}{cursor}"))
                .await;
            pages += 1;
            items.extend(page["items"].as_array().unwrap().iter().cloned());
            match page["next_before"].as_i64() {
                Some(b) => before = Some(b),
                None => return (items, pages),
            }
            assert!(pages < 500, "pagination did not end");
        }
    }
}

// @lat: [[activity#Activity read API#Admin only, per organisation]]
#[tokio::test]
async fn only_an_admin_with_an_organisation_reads_activity() {
    let gw = spawn(true).await;
    let user = gw
        .engine
        .issue_token(
            "alice",
            Some("org-a"),
            &["user".to_string()],
            Duration::from_secs(600),
        )
        .unwrap();
    let (use_admin, _) = gw
        .engine
        .issue_personal_token(
            "root",
            Some("org-a"),
            &["admin".to_string()],
            Duration::from_secs(600),
            "use",
        )
        .unwrap();
    let paths = [
        "/admin/activity/requests",
        "/admin/activity/request?request_id=a-ok",
        "/admin/activity/lifecycle",
        "/admin/activity/summary",
    ];
    for path in paths {
        assert_eq!(gw.get(None, path).await.0, 401, "{path}");
        assert_eq!(gw.get(Some("not-a-token"), path).await.0, 401, "{path}");
        assert_eq!(gw.get(Some(&user), path).await.0, 403, "{path}");
        assert_eq!(gw.get(Some(&use_admin), path).await.0, 403, "{path}");
        let (status, body) = gw.get(Some(&gw.admin(None)), path).await;
        assert_eq!(
            (status, body["error"].as_str()),
            (403, Some("no_organisation")),
            "{path}"
        );
        gw.ok(&gw.admin(Some("org-a")), path).await;
    }
    // Without a ledger the API is not there.
    let off = spawn(false).await;
    for path in paths {
        assert_eq!(
            off.get(Some(&off.admin(Some("org-a"))), path).await.0,
            404,
            "{path}"
        );
    }
}

// @lat: [[activity#Activity read API#Bounded parameters]]
#[tokio::test]
async fn parameters_are_bounded_and_unknown_ones_refused() {
    let gw = spawn(true).await;
    let t = gw.admin(Some("org-a"));
    for path in [
        "/admin/activity/requests?limit=0",
        "/admin/activity/requests?limit=101",
        "/admin/activity/requests?before=0",
        "/admin/activity/requests?before=x",
        "/admin/activity/requests?outcome=success",
        "/admin/activity/requests?app=a&app=b",
        "/admin/activity/requests?app=has%20space",
        "/admin/activity/requests?uninspected=yes",
        "/admin/activity/requests?org=org-b",
        "/admin/activity/request",
        "/admin/activity/request?request_id=has%20space",
        "/admin/activity/request?request_id=a&request_id=b",
        "/admin/activity/lifecycle?app=",
        "/admin/activity/lifecycle?org=org-b",
        "/admin/activity/summary?window_hours=0",
        "/admin/activity/summary?window_hours=721",
        "/admin/activity/summary?org=org-b",
    ] {
        assert_eq!(gw.get(Some(&t), path).await.0, 400, "{path}");
    }
}

// @lat: [[activity#Activity read API#Newest-first keyset pages]]
#[tokio::test]
async fn request_pages_are_complete_newest_first_and_bounded() {
    let gw = spawn(true).await;
    let t = gw.admin(Some("org-a"));
    let (items, pages) = gw.all(&t, "/admin/activity/requests", 100).await;
    // Org-a rows only, the console's own admin read left out.
    let want = (FILLER + 8) as usize;
    assert_eq!(items.len(), want);
    assert!(pages > want / 100);
    let seqs: Vec<i64> = items.iter().map(|i| i["seq"].as_i64().unwrap()).collect();
    assert!(
        seqs.windows(2).all(|p| p[0] > p[1]),
        "newest first, no repeats"
    );
    assert_eq!(seqs.iter().collect::<HashSet<_>>().len(), want);
    assert_eq!(items[0]["request_id"], "dup-id");
    // Small pages give the same rows.
    let (small, _) = gw.all(&t, "/admin/activity/requests", 7).await;
    assert_eq!(small, items);
    // The console's reads appear when asked for.
    let (with_reads, _) = gw
        .all(&t, "/admin/activity/requests?console_reads=true", 100)
        .await;
    assert_eq!(with_reads.len(), want + 1);
    // A filter whose only match is older than one bounded window: the first
    // page looks through its window, finds nothing, and says where to go on.
    let first = gw
        .ok(&t, "/admin/activity/requests?outcome=incomplete")
        .await;
    assert_eq!(first["items"].as_array().unwrap().len(), 0);
    assert_eq!(first["rows_searched"], 2000);
    assert!(first["next_before"].as_i64().is_some());
    let (found, _) = gw
        .all(&t, "/admin/activity/requests?outcome=incomplete", 50)
        .await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["request_id"], "a-incomplete");
    assert_eq!(found[0]["mcp_check"], "incomplete");
    assert!(
        found[0]["upstream_ms"].is_null(),
        "a missing time stays missing"
    );
    // Filters by app, tool and uninspected MCP replies.
    let (two, _) = gw.all(&t, "/admin/activity/requests?tool=add", 50).await;
    assert_eq!(two.len(), 1);
    assert_eq!(two[0]["tools"], json!(["echo", "add"]));
    let (unread, _) = gw
        .all(&t, "/admin/activity/requests?uninspected=true", 50)
        .await;
    let ids: HashSet<&str> = unread
        .iter()
        .map(|i| i["request_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, HashSet::from(["a-stream", "a-incomplete"]));
    let (none, _) = gw.all(&t, "/admin/activity/requests?app=bapp", 50).await;
    assert!(none.is_empty(), "another tenant's app gives nothing");
}

// @lat: [[activity#Activity read API#Request ID lookup]]
#[tokio::test]
async fn a_reused_request_id_is_shown_as_ambiguous_and_never_crosses_tenants() {
    let gw = spawn(true).await;
    let t = gw.admin(Some("org-a"));
    let dup = gw.ok(&t, "/admin/activity/request?request_id=dup-id").await;
    assert_eq!(dup["correlation"], "ambiguous");
    let reqs = dup["requests"].as_array().unwrap();
    assert_eq!(
        reqs.len(),
        2,
        "org-a's two records, not org-b's or the unattributed one"
    );
    assert_ne!(reqs[0]["seq"], reqs[1]["seq"], "kept apart, never merged");
    let calls = dup["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].get("request_seq").is_none(),
        "not tied to either record"
    );
    let life = dup["lifecycle"].as_array().unwrap();
    assert_eq!(
        life.iter()
            .map(|e| e["phase"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["requested", "completed"]
    );
    assert_eq!(life[1]["duration_ms"], 800);
    let one = gw.ok(&t, "/admin/activity/request?request_id=a-ok").await;
    assert_eq!(one["correlation"], "single_record");
    assert_eq!(
        one["lifecycle"].as_array().unwrap().len(),
        1,
        "a wake with no end yet"
    );
    // Org-b's ID read by org-a: nothing but the ID the reader sent itself.
    let (status, other) = gw
        .get(Some(&t), "/admin/activity/request?request_id=b-only")
        .await;
    assert_eq!(status, 200);
    let mut echoed = other.clone();
    echoed["request_id"] = Value::Null;
    assert!(!echoed.to_string().contains("b-only") && !echoed.to_string().contains("org-b"));
    assert_eq!(other["correlation"], "none");
    for list in ["requests", "tool_calls", "lifecycle"] {
        assert!(other[list].as_array().unwrap().is_empty(), "{list}");
    }
    // Org-b's admin sees its own record under the same ID, and only that.
    let b = gw.admin(Some("org-b"));
    let (_, theirs) = gw
        .get(Some(&b), "/admin/activity/request?request_id=dup-id")
        .await;
    assert_eq!(theirs["correlation"], "single_record");
    assert_eq!(theirs["requests"][0]["services"], json!(["bapp"]));
    assert!(!theirs.to_string().contains("org-a"));
}

/// A request that resolved to `operation`, and the calls recorded with its ID.
#[allow(clippy::too_many_arguments)]
fn skill_request(
    c: &rusqlite::Connection,
    n: i64,
    id: &str,
    org: &str,
    services: &str,
    operation: Option<&str>,
    tools: &str,
    calls: &[(&str, &str, &str, Option<&str>)],
) {
    c.execute(
        "INSERT INTO http_requests (instance_id, record_seq, request_id, request_id_source, occurred_at_ms,
            time_trust, method, route, org_id, sub, services, operation, tools, status, outcome, total_ms,
            calls, mcp_check, environment, data_class)
         VALUES ('seed', ?1, ?2, 'amoeba', ?3, 'witnessed', 'POST', 'hub', ?4, 'ana', ?5, ?6, ?7, 200, 'ok',
            3, 1, 'checked', 'test', 'synthetic_test')",
        params![n, id, now_ms(), org, services, operation, tools],
    )
    .unwrap();
    for (i, (service, tool, outcome, reason)) in calls.iter().enumerate() {
        c.execute(
            "INSERT INTO ledger_events (event_id, kind, instance_id, request_id, org_id, sub, occurred_at_ms,
                time_trust, service, tool, outcome, reason, content_trust, environment, data_class)
             VALUES (?1, 'tool_call', 'seed', ?2, ?3, 'ana', ?4, 'witnessed', ?5, ?6, ?7, ?8, 'witnessed',
                'test', 'synthetic_test')",
            params![format!("skill-{n}-{i}"), id, org, now_ms(), service, tool, outcome, reason],
        )
        .unwrap();
    }
}

// @lat: [[activity#Activity read API#Skill reads are named]]
#[tokio::test]
async fn a_skill_read_is_named_only_when_event_and_operation_agree() {
    let gw = spawn(true).await;
    let c = rusqlite::Connection::open(gw._dir.path().join("ledger.sqlite")).unwrap();
    c.busy_timeout(Duration::from_secs(5)).unwrap();
    let lib = r#"["skills"]"#;
    let read = Some("skill.tone.read");
    let activated = "skill.activated:tone";
    let named = |version: Value| json!({"name": "tone", "version": version});
    // (request ID, services, operation, tools, recorded calls, expected skill)
    type Call<'a> = (&'a str, &'a str, &'a str, Option<&'a str>);
    type Case<'a> = (
        &'a str,
        &'a str,
        Option<&'a str>,
        &'a str,
        Vec<Call<'a>>,
        Value,
    );
    let cases: Vec<Case> = vec![
        (
            "s-version",
            lib,
            read,
            "[]",
            vec![("skills", activated, "ok", Some("v1"))],
            named(json!("v1")),
        ),
        (
            "s-no-version",
            lib,
            read,
            "[]",
            vec![("skills", activated, "ok", None)],
            named(Value::Null),
        ),
        (
            "s-empty-version",
            lib,
            read,
            "[]",
            vec![("skills", activated, "ok", Some(""))],
            named(Value::Null),
        ),
        (
            "s-call-tool",
            lib,
            read,
            "[]",
            vec![("skills", "tone_read", "ok", None)],
            named(Value::Null),
        ),
        // An ordinary tool, and a listing: the operation without a read event.
        (
            "s-tool",
            r#"["stub"]"#,
            Some("add"),
            r#"["echo"]"#,
            vec![("stub", "echo", "ok", None)],
            Value::Null,
        ),
        ("s-list", lib, read, "[]", vec![], Value::Null),
        (
            "s-search",
            "[]",
            None,
            "[]",
            vec![("hub", "search_tools", "ok", Some("hub_local"))],
            Value::Null,
        ),
        // A read that failed or was refused.
        (
            "s-failed",
            lib,
            read,
            "[]",
            vec![("skills", "tone_read", "gateway_refused", None)],
            Value::Null,
        ),
        // Tool names a caller made up: no such operation, another skill's
        // operation, another service, and an MCP app that answered it.
        (
            "s-fake",
            r#"["stub"]"#,
            Some("add"),
            "[]",
            vec![("stub", "skill.activated:fake", "ok", None)],
            Value::Null,
        ),
        (
            "s-other",
            lib,
            read,
            "[]",
            vec![("skills", "skill.activated:fake", "ok", None)],
            Value::Null,
        ),
        (
            "s-service",
            lib,
            read,
            "[]",
            vec![("stub", activated, "ok", None)],
            Value::Null,
        ),
        (
            "s-mcp-app",
            lib,
            read,
            r#"["skill.activated:tone"]"#,
            vec![("skills", activated, "ok", None)],
            Value::Null,
        ),
        // Two reads under one ID: not tied to one record.
        (
            "s-two",
            lib,
            read,
            "[]",
            vec![
                ("skills", activated, "ok", Some("v1")),
                ("skills", activated, "ok", Some("v2")),
            ],
            Value::Null,
        ),
    ];
    for (n, (id, services, operation, tools, calls, _)) in cases.iter().enumerate() {
        skill_request(
            &c,
            90_000 + n as i64,
            id,
            "org-a",
            services,
            *operation,
            tools,
            calls,
        );
    }
    // A reused ID: two records of org-a, one read.
    skill_request(
        &c,
        90_100,
        "s-reused",
        "org-a",
        lib,
        read,
        "[]",
        &[("skills", activated, "ok", Some("v1"))],
    );
    skill_request(&c, 90_101, "s-reused", "org-a", lib, read, "[]", &[]);
    // Another organisation's read under an ID org-a also used.
    skill_request(&c, 90_102, "s-tenant", "org-a", lib, read, "[]", &[]);
    skill_request(
        &c,
        90_103,
        "s-tenant",
        "org-b",
        lib,
        read,
        "[]",
        &[("skills", activated, "ok", Some("v-b"))],
    );

    let t = gw.admin(Some("org-a"));
    let page = gw.ok(&t, "/admin/activity/requests?limit=100").await;
    let rows = page["items"].as_array().unwrap();
    let skills_of = |id: &str| -> Vec<Value> {
        rows.iter()
            .filter(|r| r["request_id"] == id)
            .map(|r| r.get("skill").cloned().expect("every row has the field"))
            .collect()
    };
    for (id, .., want) in &cases {
        assert_eq!(skills_of(id), std::slice::from_ref(want), "{id}");
        // The lookup shows the same row.
        let one = gw
            .ok(&t, &format!("/admin/activity/request?request_id={id}"))
            .await;
        assert_eq!(one["requests"][0]["skill"], *want, "{id}");
    }
    assert_eq!(skills_of("s-reused"), [Value::Null, Value::Null]);
    assert_eq!(skills_of("s-tenant"), [Value::Null]);
    let b = gw.admin(Some("org-b"));
    let (_, theirs) = gw
        .get(Some(&b), "/admin/activity/request?request_id=s-tenant")
        .await;
    assert_eq!(theirs["requests"][0]["skill"], named(json!("v-b")));
}

// @lat: [[activity#Activity read API#Lifecycle timeline]]
#[tokio::test]
async fn lifecycle_is_newest_first_and_masks_other_tenants_requests() {
    let gw = spawn(true).await;
    let t = gw.admin(Some("org-a"));
    let (items, _) = gw.all(&t, "/admin/activity/lifecycle", 1).await;
    let seqs: Vec<i64> = items.iter().map(|i| i["seq"].as_i64().unwrap()).collect();
    assert!(seqs.windows(2).all(|p| p[0] > p[1]));
    let apps: HashSet<&str> = items.iter().map(|i| i["app"].as_str().unwrap()).collect();
    assert_eq!(apps, HashSet::from(["stub", "shared"]));
    let shared: Vec<&Value> = items.iter().filter(|i| i["app"] == "shared").collect();
    assert_eq!(shared.len(), 2);
    assert!(
        shared
            .iter()
            .all(|e| e["request_id"].is_null() && e["shared"] == true)
    );
    let (stub, _) = gw.all(&t, "/admin/activity/lifecycle?app=stub", 50).await;
    assert_eq!(stub.len(), 3);
    assert_eq!(
        stub[2]["request_id"], "dup-id",
        "org-a's own request is shown"
    );
}

// @lat: [[activity#Activity read API#Summary keeps units apart]]
#[tokio::test]
async fn summary_counts_requests_tool_calls_and_wakes_apart() {
    let gw = spawn(true).await;
    let t = gw.admin(Some("org-a"));
    let s = gw.ok(&t, "/admin/activity/summary").await;
    let r = &s["requests"];
    assert_eq!(r["unit"], "http_request");
    assert_eq!(r["total"], FILLER + 8);
    assert_eq!(r["console_reads"], 1);
    assert_eq!(r["by_outcome"]["error"], 1);
    assert_eq!(r["by_outcome"]["mcp_error"], 1);
    assert_eq!(r["incomplete"], 1);
    assert_eq!(
        r["mcp_uninspected"], 2,
        "the stream and the incomplete reply"
    );
    assert_eq!(r["truncated"], false);
    let slow = &r["slowest_tools"];
    assert_eq!(slow["unit"], "single_tool_request");
    assert_eq!(slow["excluded_multi_tool"], 1);
    assert_eq!(slow["excluded_no_upstream_time"], 0);
    let echo = &slow["items"][0];
    assert_eq!(
        (echo["service"].as_str(), echo["tool"].as_str()),
        (Some("stub"), Some("echo"))
    );
    assert_eq!(echo["requests"], FILLER + 5);
    assert_eq!(echo["max_ms"], 50);
    assert_eq!(echo["mcp_uninspected"], 1);
    assert_eq!(echo["mcp_with_tool_errors"], 1);
    // Tool calls: their own unit and count, never mixed with requests.
    let c = &s["tool_calls"];
    assert_eq!(c["unit"], "hub_tool_call");
    assert_eq!(c["total"], 5);
    assert_eq!(c["by_outcome"]["ok"], 2);
    let failing = c["most_failing"].as_array().unwrap();
    assert_eq!(failing[0]["tool"], "add");
    assert_eq!(
        (
            failing[0]["app_failures"].as_i64(),
            failing[0]["gateway_refused"].as_i64()
        ),
        (Some(1), Some(1))
    );
    assert_eq!(failing[1]["tool"], "echo");
    assert_eq!(
        (failing[1]["ok"].as_i64(), failing[1]["tool_error"].as_i64()),
        (Some(2), Some(1))
    );
    // Wakes: one done, one with no recorded end, which stays unknown.
    let wakes = s["wakes"]["items"].as_array().unwrap();
    let stub = wakes.iter().find(|w| w["app"] == "stub").unwrap();
    assert_eq!(
        (
            stub["wakes"].as_i64(),
            stub["completed"].as_i64(),
            stub["unknown"].as_i64(),
            stub["p50_ms"].as_i64()
        ),
        (Some(2), Some(1), Some(1), Some(800))
    );
    let shared = wakes.iter().find(|w| w["app"] == "shared").unwrap();
    assert_eq!(shared["failed"], 1);
    // A one-hour window leaves the three-hour-old error out.
    let hour = gw.ok(&t, "/admin/activity/summary?window_hours=1").await;
    assert!(hour["requests"]["by_outcome"]["error"].is_null());
}

// @lat: [[activity#Activity read API#Coverage and gaps]]
#[tokio::test]
async fn gaps_show_own_counts_and_instance_markers_without_counts() {
    let gw = spawn(true).await;
    let t = gw.admin(Some("org-a"));
    let cov = gw.ok(&t, "/admin/activity/summary").await["coverage"].clone();
    let own = cov["org_tool_call_gaps"].as_array().unwrap();
    assert_eq!(own.len(), 1);
    assert_eq!(
        (own[0]["reason"].as_str(), own[0]["dropped"].as_i64()),
        (Some("queue_full"), Some(3))
    );
    let markers = cov["instance_markers"]["items"].as_array().unwrap();
    let req_gap = markers
        .iter()
        .find(|m| m["kind"] == "ledger.request_gap")
        .unwrap();
    assert!(req_gap.get("gap_count").is_none() && req_gap.get("dropped").is_none());
    assert!(!cov.to_string().contains("\"dropped\":7"));
    assert!(!cov.to_string().contains("\"dropped\":9"));
}

// @lat: [[activity#Activity read API#Summaries are bounded by rows examined]]
#[tokio::test]
async fn summaries_stop_at_their_row_bounds_and_say_from_when_they_are_complete() {
    use amoeba::ledger::activity::{COVERAGE_ROWS, SUMMARY_ROWS};
    let dir = tempfile::tempdir().unwrap();
    let s = settings(dir.path());
    let now = seed(&s.path, amoeba::ledger::SCHEMA_VERSION);
    {
        let c = rusqlite::Connection::open(&s.path).unwrap();
        c.execute_batch("BEGIN").unwrap();
        // Newer than every seeded wake: lifecycle rows that are not wakes,
        // one more than a summary examines, all inside the window.
        let mut stop = c
            .prepare(
                "INSERT INTO app_lifecycle_events (instance_id, instance_seq, occurred_at_ms, time_trust,
                    app, orgs, kind, phase, cause, environment, data_class)
                 VALUES ('noise', ?1, ?2, 'witnessed', 'noisy', '[\"org-a\"]', 'app.stop', 'completed',
                    'idle', 'test', 'synthetic_test')",
            )
            .unwrap();
        for n in 0..=SUMMARY_ROWS as i64 {
            stop.execute(params![n, now - 60_000 + n]).unwrap();
        }
        // One more own gap marker, and one more unattributed request gap,
        // than coverage reads per kind.
        for n in 0..=COVERAGE_ROWS as i64 {
            event(
                &c,
                900_000 + n,
                "ledger.gap",
                Some("org-a"),
                now - 30_000 + n,
                None,
                None,
                Some(("queue_full", 1)),
            );
            event(
                &c,
                950_000 + n,
                "ledger.request_gap",
                None,
                now - 30_000 + n,
                None,
                None,
                Some(("queue_full", 1)),
            );
        }
        drop(stop);
        c.execute_batch("COMMIT").unwrap();
    }
    let ledger = Ledger::open(s).unwrap();
    let sum = ledger
        .activity_summary("org-a", now - 24 * HOUR, now + 1_000)
        .unwrap();

    let wakes = &sum["wakes"];
    assert_eq!(wakes["truncated"], true);
    assert_eq!(wakes["rows_examined"], SUMMARY_ROWS);
    assert_eq!(wakes["scan_limit"], SUMMARY_ROWS);
    assert_eq!(
        wakes["items"].as_array().unwrap().len(),
        0,
        "the seeded wakes lie past the bound: left out, not shown as unknown"
    );
    let complete = wakes["complete_since_ms"].as_i64().unwrap();
    assert!(complete > now - 24 * HOUR && complete >= now - 60_000);

    // Requests and tool calls fit their bound: complete for the window.
    assert_eq!(sum["requests"]["truncated"], false);
    assert_eq!(sum["requests"]["complete_since_ms"], now - 24 * HOUR);
    assert_eq!(sum["tool_calls"]["truncated"], false);

    let cov = &sum["coverage"];
    assert_eq!(cov["org_tool_call_gaps_truncated"], true);
    let own: i64 = cov["org_tool_call_gaps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["markers"].as_i64().unwrap())
        .sum();
    assert_eq!(own, COVERAGE_ROWS as i64, "no more than the bound is read");
    assert_eq!(cov["instance_markers"]["truncated"], true);
    assert!(cov["instance_markers"]["count"].as_u64().unwrap() <= 4 * COVERAGE_ROWS as u64);
    assert!(cov["instance_markers"]["items"].as_array().unwrap().len() <= 50);

    // The coverage reads use the (kind, org_id, seq) index, not a table scan.
    let c = rusqlite::Connection::open(dir.path().join("ledger.sqlite")).unwrap();
    for sql in [
        "EXPLAIN QUERY PLAN SELECT seq FROM ledger_events
         WHERE kind = 'ledger.gap' AND org_id = 'org-a' ORDER BY seq DESC LIMIT 1001",
        "EXPLAIN QUERY PLAN SELECT seq FROM ledger_events
         WHERE kind = 'ledger.request_gap' AND org_id IS NULL AND NULL IS NULL ORDER BY seq DESC LIMIT 1001",
        "EXPLAIN QUERY PLAN SELECT occurred_at_ms FROM ledger_events
         WHERE kind = 'ledger.started' AND org_id IS NULL ORDER BY seq LIMIT 1",
    ] {
        let plan: Vec<String> = c
            .prepare(sql)
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let plan = plan.join(" | ");
        assert!(plan.contains("ix_events_kind_org_seq"), "{sql}: {plan}");
        assert!(!plan.contains("TEMP B-TREE"), "{sql}: {plan}");
    }
}

// @lat: [[activity#Activity read API#Schema 4 indexes]]
#[cfg(unix)]
#[test]
fn schema_3_stores_gain_the_activity_indexes_and_keep_every_row() {
    let dir = tempfile::tempdir().unwrap();
    let s = settings(dir.path());
    seed(&s.path, 3);
    let count = |sql: &str| -> i64 {
        rusqlite::Connection::open(&s.path)
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    };
    let before = [
        count("SELECT count(*) FROM http_requests"),
        count("SELECT count(*) FROM app_lifecycle_events"),
        count(
            "SELECT count(*) FROM ledger_events WHERE kind NOT LIKE 'ledger.%' OR kind LIKE 'ledger.%gap'",
        ),
    ];
    let l = Ledger::open(s.clone()).unwrap();
    l.shutdown();
    let after = [
        count("SELECT count(*) FROM http_requests"),
        count("SELECT count(*) FROM app_lifecycle_events"),
        count(
            "SELECT count(*) FROM ledger_events WHERE kind NOT LIKE 'ledger.%' OR kind LIKE 'ledger.%gap'",
        ),
    ];
    assert_eq!(before, after);
    assert_eq!(count("PRAGMA user_version"), 4);
    for ix in [
        "ix_requests_org_seq",
        "ix_events_kind_org_seq",
        "ix_events_request",
        "ix_lifecycle_request",
    ] {
        assert_eq!(
            count(&format!(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = '{ix}'"
            )),
            1,
            "{ix}"
        );
    }
    // The page and summary reads use them.
    let plan = |sql: &str| -> String {
        let c = rusqlite::Connection::open(&s.path).unwrap();
        let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        st.query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .join("; ")
    };
    assert!(plan("SELECT seq FROM http_requests WHERE org_id = 'org-a' AND seq < 9 ORDER BY seq DESC LIMIT 5")
        .contains("ix_requests_org_seq"));
    assert!(plan("SELECT seq FROM ledger_events WHERE kind = 'tool_call' AND org_id = 'org-a' ORDER BY seq DESC")
        .contains("ix_events_kind_org_seq"));
    assert!(plan("SELECT seq FROM ledger_events WHERE request_id = 'x' AND kind = 'tool_call' AND org_id = 'a'")
        .contains("ix_events"));
}
