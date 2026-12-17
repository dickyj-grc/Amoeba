//! Work ledger: IN-PROCESS tests.
//!
//! These assemble Amoeba's real router pieces (request_record outermost, the
//! hub, unified_auth_middleware, require_admin_role) around an in-process
//! upstream marked ready, as tests/request_log.rs does. They prove the ledger
//! code paths, NOT the standalone `amoeba` binary, Docker-managed upstreams
//! or a real Claude Code client.

use amoeba::apps::state::AppLifecycleState;
use amoeba::apps::tools::fingerprint;
use amoeba::auth::JwtEngine;
use amoeba::auth::jwt::local_engine;
use amoeba::auth::middleware::{require_admin_role, unified_auth_middleware};
use amoeba::ledger::{Ledger, LedgerSettings};
use amoeba::metering::request_log::request_record;
use amoeba::routing::{hub, ledger_routes};
use amoeba::state::AppState;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router, middleware};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;

const SECRET: &str = "ledger-test-secret";
const RESULT_CANARY: &str = "AMOEBACANARYRESULTq7d1";
const ARG_CANARY: &str = "AMOEBACANARYARGm2x8";
const QUERY_CANARY: &str = "AMOEBACANARYQUERYz5k3";
#[cfg_attr(not(feature = "ledger-test-hooks"), allow(dead_code))] // used by the saturation test only
const FORBIDDEN_USER_KEYS: [&str; 6] = [
    "queue",
    "queued",
    "capacity",
    "counters",
    "instance_id_counters",
    "rejected_queue_full",
];

type Seen = Arc<Mutex<Vec<String>>>;

async fn serve(app: Router) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

fn tools() -> Vec<Value> {
    vec![json!({"name":"echo","description":"Echo","inputSchema":{"type":"object"}})]
}

/// The upstream MCP app: notes the request ID it got; its result carries a canary.
fn upstream(seen: Seen) -> Router {
    Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, Json(req): Json<Value>| {
            let seen = seen.clone();
            async move {
                if req["method"] == "tools/call" {
                    let id = headers.get("x-request-id").and_then(|v| v.to_str().ok()).unwrap_or_default();
                    seen.lock().unwrap().push(id.to_string());
                }
                let result = match req["method"].as_str().unwrap_or_default() {
                    "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"stub","version":"1"}}),
                    "tools/list" => json!({"tools": tools()}),
                    "tools/call" => json!({"content":[{"type":"text","text": format!("ok {RESULT_CANARY}")}]}),
                    _ => json!({}),
                };
                Json(json!({"jsonrpc":"2.0","id":req["id"],"result":result}))
            }
        }),
    )
}

struct Gw {
    port: u16,
    state: Arc<AppState>,
    seen: Seen,
    dir: tempfile::TempDir,
    engine: Arc<JwtEngine>,
}

fn settings(dir: &std::path::Path, capacity: usize, delay_ms: u64) -> LedgerSettings {
    LedgerSettings {
        path: dir.join("ledger.sqlite").to_str().unwrap().to_string(),
        environment: "test-isolated".into(),
        data_class: "synthetic_test".into(),
        queue_capacity: capacity,
        durable_wait_ms: 2000,
        idle_gap_ms: 1_800_000,
        allow_test_clock: false,
        allow_test_hooks: delay_ms > 0,
        test_writer_delay_ms: delay_ms,
    }
}

async fn spawn(ledger: Option<(usize, u64)>) -> Gw {
    unsafe { std::env::set_var("AMOEBA_READINESS_TIMEOUT_MS", "200") };
    let seen: Seen = Arc::default();
    let up = serve(upstream(seen.clone())).await;
    let approved: serde_json::Map<String, Value> = tools()
        .iter()
        .map(|t| {
            (
                t["name"].as_str().unwrap().to_string(),
                json!(fingerprint(t)),
            )
        })
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    std::fs::write(
        &catalog,
        json!({
            "version": 1,
            "machines": { "local": { "type": "vm", "drivers": ["docker"], "resources": {} } },
            "services": { "stub": {
                "placement": { "type": "vm", "ip": "127.0.0.1", "port": up, "cooldown_seconds": null },
                "container": { "image": "not-started-in-this-test" },
                "interface": { "type": "mcp", "path": "/mcp" },
                "permissions": { "read": ["user"], "add": ["user"] },
                "tools": { "approved": approved }
            }}
        })
        .to_string(),
    )
    .unwrap();
    let engine = Arc::new(local_engine(SECRET));
    let state = AppState::new(
        catalog.to_str().unwrap(),
        "/nonexistent/users.json",
        engine.clone(),
        None,
    );
    state.set_app_state("stub", Arc::new(AppLifecycleState::ready()));
    state.tool_index.update("stub", &tools());
    if let Some((capacity, delay)) = ledger {
        let l = Ledger::open(settings(dir.path(), capacity, delay)).unwrap();
        assert!(state.ledger.set(l).is_ok());
    }
    let admin = Router::new()
        .route("/ledger/status", get(ledger_routes::admin_status))
        .route_layer(middleware::from_fn(require_admin_role))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            unified_auth_middleware,
        ));
    let app = Router::new()
        .route(hub::HUB_PATH, post(hub::handle))
        .route(
            "/ledger",
            get(ledger_routes::read_work).route_layer(middleware::from_fn_with_state(
                state.clone(),
                unified_auth_middleware,
            )),
        )
        .nest("/admin", admin)
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            request_record,
        ));
    let port = serve(app).await;
    Gw {
        port,
        state,
        seen,
        dir,
        engine,
    }
}

struct Cred {
    token: String,
    jti: String,
}

impl Gw {
    fn use_token(&self, sub: &str, org: &str, roles: &[&str]) -> Cred {
        let roles: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
        let (token, claims) = self
            .engine
            .issue_personal_token(sub, Some(org), &roles, Duration::from_secs(600), "use")
            .unwrap();
        Cred {
            token,
            jti: claims.jti,
        }
    }

    fn sign_in(&self, sub: &str, org: &str, roles: &[&str]) -> String {
        let roles: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
        self.engine
            .issue_token(sub, Some(org), &roles, Duration::from_secs(600))
            .unwrap()
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    async fn hub(
        &self,
        token: &str,
        params: Value,
        caller_id: Option<&str>,
    ) -> (reqwest::header::HeaderMap, Value) {
        let mut req = reqwest::Client::new()
            .post(self.url(hub::HUB_PATH))
            .bearer_auth(token)
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-06-18")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":params}));
        if let Some(id) = caller_id {
            req = req.header("x-request-id", id);
        }
        let resp = req.send().await.unwrap();
        let headers = resp.headers().clone();
        (headers, resp.json().await.unwrap())
    }

    async fn call(&self, token: &str, work_id: Option<&str>) -> Call {
        let mut args = json!({"service":"stub","tool":"echo","arguments":{"message": ARG_CANARY}});
        if let Some(w) = work_id {
            args["work_id"] = json!(w);
        }
        let (h, body) = self
            .hub(token, json!({"name":"call_tool","arguments":args}), None)
            .await;
        Call::from(h, body)
    }

    async fn read(&self, token: &str, query: &str) -> (u16, String, Value) {
        let resp = reqwest::Client::new()
            .get(self.url(&format!("/ledger?{query}")))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        let json = serde_json::from_str(&text).unwrap_or(Value::Null);
        (status, text, json)
    }

    async fn all(&self, token: &str, work: &str, limit: usize) -> Vec<Value> {
        let mut items = Vec::new();
        let mut after = 0i64;
        loop {
            let (st, _, page) = self
                .read(
                    token,
                    &format!("work_id={work}&after={after}&limit={limit}"),
                )
                .await;
            assert_eq!(st, 200, "{page}");
            items.extend(page["items"].as_array().unwrap().iter().cloned());
            match page["next_after"].as_i64() {
                Some(a) => after = a,
                None => return items,
            }
        }
    }

    #[cfg_attr(not(feature = "ledger-test-hooks"), allow(dead_code))] // used by the saturation test only
    fn store(&self) -> rusqlite::Connection {
        rusqlite::Connection::open_with_flags(
            self.dir.path().join("ledger.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap()
    }
}

#[derive(Debug)]
struct Call {
    request_id: String,
    meta: Value,
    header_ack: Option<String>,
    text: String,
}

impl Call {
    fn from(h: reqwest::header::HeaderMap, body: Value) -> Self {
        let ids: Vec<_> = h
            .get_all("x-request-id")
            .iter()
            .map(|v| v.to_str().unwrap().to_string())
            .collect();
        assert_eq!(ids.len(), 1, "exactly one x-request-id");
        Call {
            request_id: ids[0].clone(),
            meta: body["result"]["_meta"].clone(),
            header_ack: h
                .get("x-amoeba-ledger")
                .map(|v| v.to_str().unwrap().to_string()),
            text: body["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        }
    }
    fn ack(&self) -> &str {
        self.meta["amoeba/ledger"]["ack"]
            .as_str()
            .unwrap_or_default()
    }
    fn work(&self) -> String {
        self.meta["amoeba/work_id"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }
    fn resolution(&self) -> &str {
        self.meta["amoeba/work_resolution"]
            .as_str()
            .unwrap_or_default()
    }
    fn event_id(&self) -> String {
        self.meta["amoeba/ledger"]["event_id"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }
}

#[cfg_attr(not(feature = "ledger-test-hooks"), allow(dead_code))] // used by the saturation test only
fn keys(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => m.iter().for_each(|(k, v)| {
            out.push(k.clone());
            keys(v, out)
        }),
        Value::Array(a) => a.iter().for_each(|v| keys(v, out)),
        _ => {}
    }
}

#[tokio::test]
async fn ledger_off_leaves_the_hub_as_it_was() {
    let gw = spawn(None).await;
    let alice = gw.use_token("alice", "org-a", &["user"]);
    let c = gw.call(&alice.token, None).await;
    assert!(c.text.starts_with("ok"), "{c:?}");
    assert_eq!(c.meta["amoeba/request_id"], json!(c.request_id));
    assert!(c.meta.get("amoeba/ledger").is_none() && c.header_ack.is_none());
    let resp = reqwest::Client::new()
        .post(gw.url(hub::HUB_PATH))
        .bearer_auth(&alice.token)
        .header("accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
        .send()
        .await
        .unwrap();
    let tools: Value = resp.json().await.unwrap();
    let call = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "call_tool")
        .unwrap()
        .clone();
    assert!(call["inputSchema"]["properties"].get("work_id").is_none());
}

#[tokio::test]
async fn calls_are_recorded_under_amoebas_request_id_in_one_work() {
    let gw = spawn(Some((1024, 0))).await;
    let alice = gw.use_token("alice", "org-a", &["user"]);
    let mut calls = Vec::new();
    for i in 0..3 {
        let args = json!({"name":"call_tool","arguments":{"service":"stub","tool":"echo","arguments":{"message":ARG_CANARY}}});
        let (h, body) = gw
            .hub(&alice.token, args, Some(&format!("caller-chosen-{i}")))
            .await;
        calls.push(Call::from(h, body));
    }
    let w = calls[0].work();
    for (i, c) in calls.iter().enumerate() {
        assert!(
            c.text.starts_with("ok"),
            "tool result returned unchanged: {c:?}"
        );
        assert_eq!(c.meta["amoeba/request_id"], json!(c.request_id));
        assert_eq!(
            c.meta["amoeba/client_request_id"],
            json!(format!("caller-chosen-{i}"))
        );
        assert_eq!(
            (c.ack(), c.header_ack.as_deref()),
            ("durable", Some("durable"))
        );
        assert_eq!(c.work(), w);
        assert!(
            !w.contains(&alice.jti),
            "the jti is never part of a Work ID"
        );
    }
    assert_eq!(calls[0].resolution(), "opened_new");
    assert_eq!(calls[1].resolution(), "continued_within_idle_gap");
    let items = gw.all(&alice.token, &w, 50).await;
    assert_eq!(items.len(), 3);
    let upstream = gw.seen.lock().unwrap().clone();
    for (c, item) in calls.iter().zip(&items) {
        assert_eq!(
            item["request_id"],
            json!(c.request_id),
            "ledger request_id = x-request-id"
        );
        assert_eq!(item["event_id"], json!(c.event_id()), "one event per call");
        assert_eq!(item["request_id_source"], "amoeba");
        assert_eq!(item["request_event_index"], 0);
        assert!(upstream.contains(&c.request_id), "upstream got the same ID");
        assert_eq!(item["credential_ref"], json!(format!("tok:{}", alice.jti)));
        assert_eq!(
            (item["content_trust"].as_str(), item["time_trust"].as_str()),
            (Some("witnessed"), Some("witnessed"))
        );
        assert_eq!(item["data_class"], "synthetic_test");
        assert_eq!(item["outcome"], "ok", "the app answered: a witnessed call");
    }
    let seqs: Vec<i64> = items
        .iter()
        .map(|i| i["ingress_seq"].as_i64().unwrap())
        .collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]));
    let (_, _, page) = gw.read(&alice.token, &format!("work_id={w}")).await;
    assert_eq!(page["evidence"]["coverage"], "complete");
    assert_eq!(page["evidence"]["own_unrecorded_calls_exact"], true);
    assert_eq!(page["evidence"]["classes"]["verified"], "not_available");
    assert_eq!(page["evidence"]["classes"]["client_logged"], "not_ingested");
    // Several works for one identity, and the explicit echo.
    let w2 = gw.call(&alice.token, Some("new")).await;
    assert_eq!(w2.resolution(), "opened_new_on_request");
    let back = gw.call(&alice.token, Some(&w)).await;
    assert_eq!(
        (back.work(), back.resolution()),
        (w.clone(), "requested_accepted")
    );
    // A result the gateway made itself is recorded, but never as witnessed.
    let (h, body) = gw
        .hub(
            &alice.token,
            json!({"name":"call_tool","arguments":{"service":"nope","tool":"echo","work_id": w}}),
            None,
        )
        .await;
    let refused = Call::from(h, body);
    assert_eq!(refused.ack(), "durable");
    let last = gw.all(&alice.token, &w, 200).await.pop().unwrap();
    assert_eq!(last["event_id"], json!(refused.event_id()));
    assert_eq!(last["outcome"], "gateway_refused");
}

#[tokio::test]
async fn other_owners_tenants_and_missing_works_look_the_same() {
    let gw = spawn(Some((1024, 0))).await;
    let alice = gw.use_token("alice", "org-a", &["user"]);
    let bob = gw.use_token("bob", "org-a", &["user"]);
    let carol = gw.use_token("carol", "org-b", &["user"]);
    let root_use = gw.use_token("root", "org-a", &["admin", "user"]);
    let admin_a = gw.sign_in("root", "org-a", &["admin", "user"]);
    let w = gw.call(&alice.token, None).await.work();
    let wc = gw.call(&carol.token, None).await.work();
    let fake = format!("w_20261215T0000_{}", uuid::Uuid::new_v4().simple());
    let mut answers = HashSet::new();
    for (token, work) in [
        (&bob.token, &w),
        (&carol.token, &w),
        (&alice.token, &fake),
        (&root_use.token, &w),
        (&admin_a, &wc),
    ] {
        let (st, body, _) = gw.read(token, &format!("work_id={work}")).await;
        answers.insert((st, body));
    }
    assert_eq!(answers.len(), 1, "one identical answer: {answers:?}");
    assert_eq!(answers.iter().next().unwrap().0, 404);
    let (st, _, _) = gw.read(&admin_a, &format!("work_id={w}")).await;
    assert_eq!(st, 200, "an admin reads works of their own org");
    // Echoing someone else's work, or one that does not exist, attaches nothing.
    let before = gw.all(&alice.token, &w, 50).await.len();
    for token in [&bob.token, &carol.token] {
        let c = gw.call(token, Some(&w)).await;
        assert_ne!(c.work(), w);
        assert_eq!(c.resolution(), "requested_not_accepted_opened_new");
    }
    assert_eq!(
        gw.call(&bob.token, Some(&fake)).await.resolution(),
        "requested_not_accepted_opened_new"
    );
    assert_eq!(gw.all(&alice.token, &w, 50).await.len(), before);
    // Instance status: admin sign-in only.
    for (token, want) in [(&alice.token, 403), (&root_use.token, 403), (&admin_a, 200)] {
        let st = reqwest::Client::new()
            .get(gw.url("/admin/ledger/status"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(st.as_u16(), want);
    }
}

#[tokio::test]
async fn keyset_pages_are_complete_without_duplicates() {
    let gw = spawn(Some((1024, 0))).await;
    let alice = gw.use_token("alice", "org-a", &["user"]);
    let w = gw.call(&alice.token, Some("new")).await.work();
    for _ in 0..24 {
        gw.call(&alice.token, Some(&w)).await;
    }
    let full: Vec<Value> = gw.all(&alice.token, &w, 200).await;
    assert_eq!(full.len(), 25);
    for limit in [1, 2, 7] {
        let items = gw.all(&alice.token, &w, limit).await;
        assert_eq!(items, full, "limit {limit}");
    }
    let seqs: Vec<i64> = full.iter().map(|i| i["seq"].as_i64().unwrap()).collect();
    assert!(seqs.windows(2).all(|p| p[0] < p[1]));
    for bad in [
        "limit=0",
        "limit=201",
        "after=-1",
        "after=x",
        "foo=1",
        "",
        "work_id=a&work_id=b",
    ] {
        let q = if bad.starts_with("work_id") || bad.is_empty() {
            bad.to_string()
        } else {
            format!("work_id={w}&{bad}")
        };
        let (st, _, _) = gw.read(&alice.token, &q).await;
        assert_eq!(st, 400, "{bad}");
    }
}

#[tokio::test]
async fn a_new_credential_never_joins_a_work_silently() {
    let gw = spawn(Some((1024, 0))).await;
    let t1 = gw.use_token("alice", "org-a", &["user"]);
    let a = gw.call(&t1.token, None).await;
    let wr = a.work();
    assert_eq!(a.resolution(), "opened_new");
    let t2 = gw.use_token("alice", "org-a", &["user"]);
    let b = gw.call(&t2.token, None).await;
    assert_ne!(b.work(), wr, "rotation opens a new work");
    assert_eq!(b.resolution(), "opened_new_credential_changed");
    assert_eq!(b.meta["amoeba/predecessor_work_id"], json!(wr));
    let d = gw.call(&t2.token, Some(&wr)).await;
    assert_eq!(
        (d.work(), d.resolution()),
        (wr.clone(), "requested_accepted_cross_credential")
    );
    let items = gw.all(&t1.token, &wr, 50).await;
    let creds: HashSet<_> = items
        .iter()
        .map(|i| i["credential_ref"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        creds,
        HashSet::from([format!("tok:{}", t1.jti), format!("tok:{}", t2.jti)])
    );
    assert!(items.iter().all(|i| i["sub"] == "alice"));
    // A sign-in token carries no app credential: recorded, but in no work.
    let s = gw
        .call(&gw.sign_in("alice", "org-a", &["user"]), None)
        .await;
    assert_eq!(
        (s.ack(), s.resolution(), s.work().as_str()),
        ("durable", "not_associated_no_app_credential", "")
    );
    // Another person cannot ride the rotation.
    let bob = gw.use_token("bob", "org-a", &["user"]);
    assert_ne!(gw.call(&bob.token, Some(&wr)).await.work(), wr);
}

// Needs the slowed writer, a test-only control: `--features ledger-test-hooks`.
#[cfg(feature = "ledger-test-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn saturation_is_reported_and_found_without_the_queue() {
    let gw = Arc::new(spawn(Some((2, 300))).await);
    let alice = gw.use_token("alice", "org-a", &["user"]);
    let bob = gw.use_token("bob", "org-a", &["user"]);
    let wb = gw.call(&bob.token, None).await.work();
    let (_, bob_before, _) = gw.read(&bob.token, &format!("work_id={wb}")).await;
    let wa = gw.call(&alice.token, Some("new")).await.work();
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let gw = gw.clone();
        let token = alice.token.clone();
        let wa = wa.clone();
        tasks.push(tokio::spawn(
            async move { gw.call(&token, Some(&wa)).await },
        ));
    }
    let mut calls = Vec::new();
    for t in tasks {
        calls.push(t.await.unwrap());
    }
    assert!(
        calls.iter().all(|c| c.text.starts_with("ok")),
        "every tool result came back"
    );
    assert!(
        calls
            .iter()
            .all(|c| c.header_ack.as_deref() == Some(c.ack()))
    );
    let refused: Vec<_> = calls.iter().filter(|c| c.ack() == "not_recorded").collect();
    assert!(!refused.is_empty(), "the queue saturated");
    assert!(
        refused
            .iter()
            .all(|c| c.meta["amoeba/ledger"]["reason"] == "queue_full")
    );
    // Wait for the writer to drain and write the gap rows.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let (_, _, page) = gw.read(&alice.token, &format!("work_id={wa}")).await;
    assert_eq!(page["evidence"]["coverage"], "possibly_incomplete");
    assert_eq!(
        page["evidence"]["own_unrecorded_calls"],
        json!(refused.len())
    );
    assert_eq!(
        page["evidence"]["own_unrecorded_calls_exact"], true,
        "every refusal was counted"
    );
    let mut k = Vec::new();
    keys(&page, &mut k);
    assert!(
        !k.iter().any(|k| FORBIDDEN_USER_KEYS.contains(&k.as_str())),
        "{k:?}"
    );
    let (_, bob_after, _) = gw.read(&bob.token, &format!("work_id={wb}")).await;
    assert_eq!(
        bob_after, bob_before,
        "alice's refusals do not show in bob's view"
    );
    let recorded = gw.all(&alice.token, &wa, 200).await.len() - 1;
    assert_eq!(recorded + refused.len(), 20, "recorded + refused = calls");
    gw.state.ledger.get().unwrap().shutdown();
    let db = gw.store();
    let gaps: i64 = db
        .query_row("SELECT coalesce(sum(gap_count),0) FROM ledger_events WHERE kind='ledger.gap' AND sub='alice'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(gaps as usize, refused.len(), "gap rows count every refusal");
    // Read from the store alone: the stop marker's high-water mark against the stored numbers.
    let (high, n): (i64, i64) = db
        .query_row(
            "SELECT (SELECT ingress_high FROM ledger_events WHERE kind='ledger.stopped'),
                    (SELECT count(*) FROM ledger_events WHERE ingress_seq IS NOT NULL)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (high - n) as usize,
        refused.len(),
        "holes in ingress_seq up to the stop mark = calls never stored"
    );
}

#[tokio::test]
async fn durable_events_survive_restart_and_an_unclean_stop_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let alice = amoeba::auth::Claims {
        sub: "alice".into(),
        org_id: Some("org-a".into()),
        roles: vec!["user".into()],
        jti: "jti-1".into(),
        kind: Some("use".into()),
        ..Default::default()
    };
    let event = |l: &Ledger| {
        amoeba::ledger::call_event(
            l.ingress(),
            &alice,
            "call_tool",
            &json!({"service":"stub","tool":"echo"}),
            "ok",
            None,
        )
    };
    let l = Ledger::open(settings(dir.path(), 64, 0)).unwrap();
    let mut work = String::new();
    for _ in 0..5 {
        let ack = l.record(event(&l)).await;
        assert_eq!(ack.ack, "durable");
        work = ack.committed.unwrap().work_id.unwrap();
    }
    let before = l.read_work(&alice, false, &work, 0, 50).unwrap().unwrap();
    assert_eq!(before["evidence"]["coverage"], "complete");
    l.shutdown();
    drop(l);
    // Clean restart: same page.
    let l = Ledger::open(settings(dir.path(), 64, 0)).unwrap();
    let again = l.read_work(&alice, false, &work, 0, 50).unwrap().unwrap();
    assert_eq!(again["items"], before["items"]);
    assert_eq!(again["evidence"]["coverage"], "complete");
    for _ in 0..5 {
        assert_eq!(l.record(event(&l)).await.ack, "durable");
    }
    // Stop without shutdown(): the clean marker is never written (as after a crash).
    drop(l);
    std::thread::sleep(Duration::from_millis(1500));
    let l = Ledger::open(settings(dir.path(), 64, 0)).unwrap();
    let after = l.read_work(&alice, false, &work, 0, 50).unwrap().unwrap();
    assert_eq!(
        after["items"].as_array().unwrap().len(),
        10,
        "every durable event is still there"
    );
    assert_eq!(after["evidence"]["coverage"], "possibly_incomplete");
    // Calls lost in the crash were never counted: 0 is a lower bound only.
    assert_eq!(after["evidence"]["own_unrecorded_calls"], 0);
    assert_eq!(after["evidence"]["own_unrecorded_calls_exact"], false);
    l.shutdown();
    let db = rusqlite::Connection::open(dir.path().join("ledger.sqlite")).unwrap();
    let recovered: i64 = db
        .query_row(
            "SELECT count(*) FROM ledger_events WHERE kind='ledger.recovered'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(recovered, 1);
    let ok: String = db
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ok, "ok");
    assert!(
        db.execute("DELETE FROM ledger_events", []).is_err(),
        "append-only"
    );
}

#[tokio::test]
async fn no_tokens_arguments_queries_or_results_reach_the_ledger() {
    let gw = spawn(Some((1024, 0))).await;
    let alice = gw.use_token("alice", "org-a", &["user"]);
    let admin = gw.sign_in("root", "org-a", &["admin", "user"]);
    let w = gw.call(&alice.token, None).await.work();
    let (h, body) = gw
        .hub(
            &alice.token,
            json!({"name":"search_tools","arguments":{"query": QUERY_CANARY}}),
            None,
        )
        .await;
    assert_eq!(Call::from(h, body).ack(), "durable");
    let (_, page, _) = gw.read(&alice.token, &format!("work_id={w}")).await;
    let status = reqwest::Client::new()
        .get(gw.url("/admin/ledger/status"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    gw.state.ledger.get().unwrap().shutdown();
    let mut bytes = Vec::new();
    for f in ["ledger.sqlite", "ledger.sqlite-wal", "ledger.sqlite-shm"] {
        bytes.extend(std::fs::read(gw.dir.path().join(f)).unwrap_or_default());
    }
    let haystacks = [String::from_utf8_lossy(&bytes).to_string(), page, status];
    for needle in [
        ARG_CANARY,
        QUERY_CANARY,
        RESULT_CANARY,
        alice.token.as_str(),
        admin.as_str(),
        SECRET,
    ] {
        for h in &haystacks {
            assert!(
                !h.contains(needle),
                "found a secret or payload in ledger output"
            );
        }
    }
}

// ---------------------------------------------------------------- hardening

#[cfg(unix)]
fn mode_of(p: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o7777
}

#[cfg(unix)]
fn set_mode(p: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn open_and_close(s: &LedgerSettings) -> Result<(), String> {
    let l = Ledger::open(s.clone())?;
    l.shutdown();
    drop(l);
    Ok(())
}

fn store_version(path: &str) -> i64 {
    let c = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    c.query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap()
}

// @lat: [[ledger#Store file protection]]
#[cfg(unix)]
#[test]
fn store_files_are_private_and_unsafe_paths_are_refused() {
    let dir = tempfile::tempdir().unwrap(); // 0700
    let s = settings(dir.path(), 16, 0);
    let db = std::path::PathBuf::from(&s.path);
    let wal = std::path::PathBuf::from(format!("{}-wal", s.path));
    let shm = std::path::PathBuf::from(format!("{}-shm", s.path));

    // New store: database, WAL and SHM all 0600 while the ledger is open.
    let l = Ledger::open(s.clone()).unwrap();
    assert_eq!(mode_of(&db), 0o600);
    assert!(wal.exists() && shm.exists());
    assert_eq!((mode_of(&wal), mode_of(&shm)), (0o600, 0o600));
    l.shutdown();
    drop(l);

    // A pre-release store left at 0644 is tightened.
    set_mode(&db, 0o644);
    if wal.exists() {
        set_mode(&wal, 0o644);
    }
    let l = Ledger::open(s.clone()).unwrap();
    assert_eq!(
        (mode_of(&db), mode_of(&wal), mode_of(&shm)),
        (0o600, 0o600, 0o600)
    );
    l.shutdown();
    drop(l);

    // A directory others can write to is refused.
    set_mode(dir.path(), 0o770);
    let e = open_and_close(&s).unwrap_err();
    assert!(e.contains("writable by group or others"), "{e}");
    set_mode(dir.path(), 0o700);

    // The database path as a symlink (to a file or dangling) is refused; the target is untouched.
    let other = tempfile::tempdir().unwrap();
    let target = other.path().join("elsewhere.sqlite");
    std::fs::write(&target, b"not a ledger").unwrap();
    let d2 = tempfile::tempdir().unwrap();
    let s2 = settings(d2.path(), 16, 0);
    std::os::unix::fs::symlink(&target, &s2.path).unwrap();
    let e = open_and_close(&s2).unwrap_err();
    assert!(e.contains("not a symlink"), "{e}");
    assert_eq!(std::fs::read(&target).unwrap(), b"not a ledger");
    std::fs::remove_file(&s2.path).unwrap();
    std::os::unix::fs::symlink(other.path().join("missing.sqlite"), &s2.path).unwrap();
    assert!(open_and_close(&s2).unwrap_err().contains("not a symlink"));
    assert!(!other.path().join("missing.sqlite").exists());

    // A WAL file that is a symlink is refused too.
    let d3 = tempfile::tempdir().unwrap();
    let s3 = settings(d3.path(), 16, 0);
    open_and_close(&s3).unwrap();
    let _ = std::fs::remove_file(format!("{}-wal", s3.path));
    std::os::unix::fs::symlink(&target, format!("{}-wal", s3.path)).unwrap();
    assert!(open_and_close(&s3).unwrap_err().contains("not a symlink"));

    // A second hard link to the database is refused.
    let d4 = tempfile::tempdir().unwrap();
    let s4 = settings(d4.path(), 16, 0);
    open_and_close(&s4).unwrap();
    std::fs::hard_link(&s4.path, d4.path().join("copy.sqlite")).unwrap();
    assert!(open_and_close(&s4).unwrap_err().contains("hard links"));

    // The store directory itself as a symlink is refused.
    let d5 = tempfile::tempdir().unwrap();
    let link_dir = d5.path().join("linked");
    std::os::unix::fs::symlink(dir.path(), &link_dir).unwrap();
    let s5 = settings(&link_dir, 16, 0);
    assert!(open_and_close(&s5).unwrap_err().contains("not a symlink"));
}

/// A schema 1 store as pre-release builds wrote them: made from the schema 1
/// SQL, with one start and one clean stop, at `user_version` `version`.
fn prerelease_store(path: &str, version: i64) {
    let c = rusqlite::Connection::open(path).unwrap();
    c.execute_batch(&amoeba::ledger::schema_sql(1).unwrap())
        .unwrap();
    for (kind, at) in [("ledger.started", 1_000), ("ledger.stopped", 2_000)] {
        c.execute(
            "INSERT INTO ledger_events (event_id, kind, instance_id, occurred_at_ms, time_trust,
                content_trust, environment, data_class)
             VALUES (?1, ?2, 'prerelease-instance', ?3, 'witnessed', 'witnessed', 'prerelease', 'synthetic_test')",
            rusqlite::params![format!("prerelease-{kind}"), kind, at],
        )
        .unwrap();
    }
    c.execute(
        "INSERT INTO ledger_meta (key, value) VALUES ('clean_shutdown', '1')",
        [],
    )
    .unwrap();
    c.pragma_update(None, "user_version", version).unwrap();
}

/// Every stored row of `table`, in order, as text.
fn dump(path: &str, table: &str) -> Vec<String> {
    let c = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    let mut stmt = c
        .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
        .unwrap();
    let n = stmt.column_count();
    stmt.query_map([], |r| {
        let mut row = Vec::new();
        for i in 0..n {
            row.push(match r.get_ref(i)? {
                rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                other => format!("{other:?}"),
            });
        }
        Ok(row.join("|"))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// The schema objects of a store, as SQLite keeps them.
fn objects(path: &str) -> Vec<String> {
    let c = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    let mut stmt = c
        .prepare("SELECT type || ' ' || name || ': ' || coalesce(sql, '') FROM sqlite_master ORDER BY type, name")
        .unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

// @lat: [[ledger#Schema version]]
#[test]
fn schema_version_is_recorded_adopted_or_refused_without_changes() {
    // Fresh store: the current schema, 3.
    let dir = tempfile::tempdir().unwrap();
    let s = settings(dir.path(), 16, 0);
    open_and_close(&s).unwrap();
    assert_eq!(store_version(&s.path), amoeba::ledger::SCHEMA_VERSION);
    assert_eq!(amoeba::ledger::SCHEMA_VERSION, 4);

    // A pre-release store (schema 1 objects, user_version 0, with rows) is
    // adopted and migrated, its rows kept.
    let dir = tempfile::tempdir().unwrap();
    let s = settings(dir.path(), 16, 0);
    prerelease_store(&s.path, 0);
    let rows = |p: &str| -> i64 {
        let c =
            rusqlite::Connection::open_with_flags(p, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        c.query_row("SELECT count(*) FROM ledger_events", [], |r| r.get(0))
            .unwrap()
    };
    let before = rows(&s.path);
    assert!(before >= 2); // ledger.started + ledger.stopped
    open_and_close(&s).unwrap();
    assert_eq!(store_version(&s.path), amoeba::ledger::SCHEMA_VERSION);
    assert!(rows(&s.path) >= before + 2); // nothing lost; the new start and stop added

    // Refused, byte for byte unchanged: a newer version, an invalid version,
    // an unversioned store of another shape, and a foreign database.
    let refused = |label: &str, setup: &dyn Fn(&rusqlite::Connection), expect: &str| {
        let d = tempfile::tempdir().unwrap();
        let s = settings(d.path(), 16, 0);
        if label.starts_with("ledger") {
            open_and_close(&s).unwrap();
            let c = rusqlite::Connection::open(&s.path).unwrap();
            c.pragma_update(None, "journal_mode", "DELETE").unwrap(); // one file to compare
            setup(&c);
        } else {
            let c = rusqlite::Connection::open(&s.path).unwrap();
            setup(&c);
        }
        let bytes = std::fs::read(&s.path).unwrap();
        let e = open_and_close(&s).unwrap_err();
        assert!(
            e.contains(expect) && e.contains("not changed"),
            "{label}: {e}"
        );
        assert_eq!(
            std::fs::read(&s.path).unwrap(),
            bytes,
            "{label}: store changed"
        );
    };
    refused(
        "ledger, newer version",
        &|c| c.pragma_update(None, "user_version", 7).unwrap(),
        "newer than this build",
    );
    refused(
        "ledger, invalid version",
        &|c| c.pragma_update(None, "user_version", -1).unwrap(),
        "invalid schema version",
    );
    refused(
        "ledger, pre-release store without ingress_high",
        &|c| {
            c.pragma_update(None, "user_version", 0).unwrap();
            c.execute_batch("ALTER TABLE ledger_events DROP COLUMN ingress_high")
                .unwrap();
        },
        "does not match schema",
    );
    refused(
        "ledger, schema 1 with an extra object",
        &|c| {
            c.execute_batch("PRAGMA user_version = 1; DROP TABLE http_requests; CREATE TABLE extra (x INTEGER);")
                .unwrap()
        },
        "objects differ",
    );
    refused(
        "ledger, current schema without a trigger",
        &|c| {
            c.execute_batch("DROP TRIGGER http_requests_no_delete")
                .unwrap()
        },
        "objects differ",
    );
    refused(
        "foreign database",
        &|c| {
            c.execute_batch("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT); INSERT INTO notes (body) VALUES ('keep me');").unwrap()
        },
        "does not match schema",
    );
}

// @lat: [[ledger#Test-only controls]]
#[cfg(not(feature = "ledger-test-hooks"))]
#[test]
fn release_builds_refuse_test_controls_before_touching_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = settings(dir.path(), 16, 250);
    let e = open_and_close(&s).unwrap_err();
    assert!(
        e.contains("test_writer_delay_ms") && e.contains("ledger-test-hooks"),
        "{e}"
    );
    s.test_writer_delay_ms = 0;
    s.allow_test_hooks = false;
    s.allow_test_clock = true;
    assert!(open_and_close(&s).unwrap_err().contains("allow_test_clock"));
    assert!(
        !std::path::Path::new(&s.path).exists(),
        "no store file was created"
    );
}

// ---------------------------------------------------------------- HTTP request records

/// Waits until `sql` (one integer) reaches `want`, reading the store alone.
async fn wait_count(path: &std::path::Path, sql: &str, want: i64) -> i64 {
    let mut got = -1;
    for _ in 0..250 {
        if let Ok(c) =
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            && let Ok(n) = c.query_row(sql, [], |r| r.get::<_, i64>(0))
        {
            got = n;
            if n >= want {
                return n;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    got
}

// @lat: [[ledger#HTTP request records#Migration]]
#[cfg(unix)]
#[test]
fn schema_1_stores_migrate_in_place_keeping_rows_and_modes() {
    let dir = tempfile::tempdir().unwrap();
    let s = settings(dir.path(), 16, 0);
    prerelease_store(&s.path, 1);
    set_mode(std::path::Path::new(&s.path), 0o644);
    let events = dump(&s.path, "ledger_events");
    let meta = dump(&s.path, "ledger_meta");
    let l = Ledger::open(s.clone()).unwrap();
    // While open: database, WAL and SHM are all owner-only.
    for f in ["", "-wal", "-shm"] {
        assert_eq!(
            mode_of(std::path::Path::new(&format!("{}{f}", s.path))),
            0o600,
            "{f}"
        );
    }
    l.shutdown();
    drop(l);
    assert_eq!(store_version(&s.path), amoeba::ledger::SCHEMA_VERSION);
    // Every schema 1 row is still there, unchanged, before the new ones.
    let after = dump(&s.path, "ledger_events");
    assert_eq!(after[..events.len()], events[..]);
    assert_eq!(dump(&s.path, "ledger_meta").len(), meta.len());
    assert!(dump(&s.path, "http_requests").is_empty());
    // Same objects as a store made fresh at the current schema.
    let fresh = tempfile::tempdir().unwrap();
    let f = settings(fresh.path(), 16, 0);
    open_and_close(&f).unwrap();
    assert_eq!(objects(&s.path), objects(&f.path));
    // A second start finds schema 2 and changes nothing about it.
    open_and_close(&s).unwrap();
    assert_eq!(objects(&s.path), objects(&f.path));
    assert_eq!(mode_of(std::path::Path::new(&s.path)), 0o600);
}

/// A record as the request log writes it, for direct ledger tests.
fn record(
    request_id: &str,
    org: Option<&str>,
    caller: Option<&str>,
) -> amoeba::metering::request_log::Record {
    use amoeba::metering::request_log::{IdSource, Outcome, Record};
    Record {
        request_id: request_id.into(),
        client_request_id: None,
        request_id_source: IdSource::Amoeba,
        at_ms: 1_765_000_000_000,
        method: "POST".into(),
        route: "hub",
        caller: caller.map(str::to_string),
        org: org.map(str::to_string),
        services: vec!["stub".into()],
        operation: None,
        tools: vec!["echo".into()],
        status: 200,
        outcome: Outcome::Ok,
        reason: None,
        wake_ms: None,
        upstream_ms: Some(3),
        total_ms: 4,
        calls: 1,
        mcp_check: None,
        mcp_replies: None,
        ledger: None,
        wake_id: None,
        wake_joined: None,
    }
}

// @lat: [[ledger#HTTP request records#One row per record]]
#[tokio::test]
async fn request_records_are_stored_once_even_when_their_id_repeats() {
    let dir = tempfile::tempdir().unwrap();
    let l = Ledger::open(settings(dir.path(), 64, 0)).unwrap();
    let r = record("same-id", Some("org-a"), Some("alice"));
    // The same record handed over twice: stored once.
    assert_eq!(
        l.record_request(1, &r, Some("alice".into()), None),
        "queued"
    );
    assert_eq!(
        l.record_request(1, &r, Some("alice".into()), None),
        "queued"
    );
    // Another record with the same request ID (a trusted retry): its own row.
    assert_eq!(
        l.record_request(2, &r, Some("alice".into()), None),
        "queued"
    );
    l.shutdown();
    let status = l.admin_status();
    assert_eq!(status["http_requests"]["committed"], 2);
    assert_eq!(status["http_requests"]["duplicates_ignored"], 1);
    // After the writer stopped, a record is dropped and says so.
    assert_eq!(
        l.record_request(3, &r, Some("alice".into()), None),
        "writer_down"
    );
    assert_eq!(l.admin_status()["http_requests"]["dropped_writer_down"], 1);
    let path = dir.path().join("ledger.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    let (rows, ids): (i64, i64) = db
        .query_row(
            "SELECT count(*), count(DISTINCT record_seq) FROM http_requests WHERE request_id = 'same-id'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((rows, ids), (2, 2));
    assert!(
        db.execute("DELETE FROM http_requests", []).is_err(),
        "append-only"
    );
    assert!(
        db.execute("UPDATE http_requests SET outcome = 'x'", [])
            .is_err(),
        "append-only"
    );
}

// @lat: [[ledger#HTTP request records#Reading and isolation]]
#[tokio::test]
async fn stored_requests_are_read_per_owner_and_tenant() {
    let dir = tempfile::tempdir().unwrap();
    let l = Ledger::open(settings(dir.path(), 64, 0)).unwrap();
    let rows = [
        ("a1", Some("org-a"), Some("alice")),
        ("a2", Some("org-a"), Some("bob")),
        ("b1", Some("org-b"), Some("carol")),
        ("anon", None, None),
    ];
    for (n, (id, org, sub)) in rows.iter().enumerate() {
        let r = record(id, *org, *sub);
        assert_eq!(
            l.record_request(n as u64 + 1, &r, sub.map(str::to_string), None),
            "queued"
        );
    }
    l.shutdown();
    let claims = |sub: &str, org: Option<&str>| amoeba::auth::Claims {
        sub: sub.into(),
        org_id: org.map(str::to_string),
        ..Default::default()
    };
    let ids = |page: Value| -> Vec<String> {
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["request_id"].as_str().unwrap().to_string())
            .collect()
    };
    let read = |c: &amoeba::auth::Claims, admin, anon| {
        ids(l.read_requests(c, admin, anon, 0, 50).unwrap())
    };
    let alice = claims("alice", Some("org-a"));
    assert_eq!(read(&alice, false, false), ["a1"]);
    assert_eq!(
        read(&alice, false, true),
        ["a1"],
        "no unattributed rows for a user"
    );
    let admin_a = claims("root", Some("org-a"));
    assert_eq!(read(&admin_a, true, false), ["a1", "a2"]);
    assert_eq!(read(&admin_a, true, true), ["a1", "a2", "anon"]);
    let admin_b = claims("root", Some("org-b"));
    assert_eq!(read(&admin_b, true, false), ["b1"]);
    assert!(
        read(&claims("x", None), true, true).is_empty(),
        "no org, nothing"
    );
    // Keyset pages: complete, no duplicates.
    let first = l.read_requests(&admin_a, true, true, 0, 2).unwrap();
    let after = first["next_after"].as_i64().unwrap();
    let second = l.read_requests(&admin_a, true, true, after, 2).unwrap();
    assert_eq!(ids(first), ["a1", "a2"]);
    assert_eq!(ids(second.clone()), ["anon"]);
    assert!(second["next_after"].is_null());
}

// @lat: [[ledger#HTTP request records#Recorded at the gateway]]
#[tokio::test]
async fn hub_requests_and_refusals_are_stored_beside_their_tool_events() {
    let gw = spawn(Some((1024, 0))).await;
    let alice = gw.use_token("alice", "org-a", &["user"]);
    let call = gw.call(&alice.token, None).await;
    assert_eq!(call.ack(), "durable");
    // No token: refused before any identity is known.
    let res = reqwest::Client::new()
        .post(gw.url(hub::HUB_PATH))
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 401);
    let refused_id = res.headers()["x-request-id"].to_str().unwrap().to_string();
    let path = gw.dir.path().join("ledger.sqlite");
    assert_eq!(
        wait_count(&path, "SELECT count(*) FROM http_requests", 2).await,
        2
    );
    let records = gw.state.requests.recent();
    assert!(
        records.iter().all(|r| r.ledger == Some("queued")),
        "{records:#?}"
    );
    let db =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    // The hub call: one request row and its tool event, joined by the ID.
    let (route, outcome, check, sub, org, tool_kind, tool): (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        String,
    ) = db
        .query_row(
            "SELECT h.route, h.outcome, h.mcp_check, h.sub, h.org_id, e.kind, e.tool
             FROM http_requests h JOIN ledger_events e ON e.request_id = h.request_id
             WHERE h.request_id = ?1",
            [&call.request_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        (route.as_str(), outcome.as_str(), check.as_deref()),
        ("hub", "ok", Some("checked"))
    );
    assert_eq!(
        (sub.as_deref(), org.as_deref()),
        (Some("alice"), Some("org-a"))
    );
    assert_eq!((tool_kind.as_str(), tool.as_str()), ("tool_call", "echo"));
    // The refusal: stored with no identity at all, nothing invented.
    let (status, outcome, reason, caller, sub, org): (i64, String, Option<String>, Option<String>, Option<String>, Option<String>) = db
        .query_row(
            "SELECT status, outcome, reason, caller, sub, org_id FROM http_requests WHERE request_id = ?1",
            [&refused_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .unwrap();
    assert_eq!((status, outcome.as_str()), (401, "rejected"));
    assert_eq!(reason.as_deref(), Some("unauthorized"));
    assert_eq!((caller, sub, org), (None, None, None));
    // Not a work: request rows never join one.
    let in_work: i64 = db
        .query_row(
            "SELECT count(*) FROM ledger_events WHERE request_id = ?1",
            [&refused_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(in_work, 0);
}

// @lat: [[ledger#HTTP request records#Recorded at the gateway]]
#[tokio::test]
async fn stored_requests_survive_a_restart_and_hold_no_payloads() {
    let gw = spawn(Some((1024, 0))).await;
    let alice = gw.use_token("alice", "org-a", &["user"]);
    gw.call(&alice.token, None).await;
    gw.hub(
        &alice.token,
        json!({"name":"search_tools","arguments":{"query": QUERY_CANARY}}),
        Some("caller-trace-1"),
    )
    .await;
    let path = gw.dir.path().join("ledger.sqlite");
    assert_eq!(
        wait_count(&path, "SELECT count(*) FROM http_requests", 2).await,
        2
    );
    let before = dump(path.to_str().unwrap(), "http_requests");
    let ledger = gw.state.ledger.get().unwrap().clone();
    ledger.shutdown();
    // A new process: the rows are still there, unchanged, and the stop was clean.
    let l = Ledger::open(settings(gw.dir.path(), 64, 0)).unwrap();
    l.shutdown();
    assert_eq!(dump(path.to_str().unwrap(), "http_requests"), before);
    let recovered: i64 = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM ledger_events WHERE kind = 'ledger.recovered'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(recovered, 0);
    assert!(
        before.iter().any(|r| r.contains("caller-trace-1")),
        "client_request_id kept"
    );
    let mut bytes = Vec::new();
    for f in ["ledger.sqlite", "ledger.sqlite-wal", "ledger.sqlite-shm"] {
        bytes.extend(std::fs::read(gw.dir.path().join(f)).unwrap_or_default());
    }
    let text = String::from_utf8_lossy(&bytes);
    for needle in [
        ARG_CANARY,
        QUERY_CANARY,
        RESULT_CANARY,
        alice.token.as_str(),
        SECRET,
    ] {
        assert!(
            !text.contains(needle),
            "found a payload or secret in the store"
        );
    }
}

// @lat: [[ledger#HTTP request records#Drops and failures are counted]]
#[tokio::test]
async fn a_failed_commit_is_counted_and_written_as_a_request_gap() {
    let dir = tempfile::tempdir().unwrap();
    let l = Ledger::open(settings(dir.path(), 64, 0)).unwrap();
    let path = dir.path().join("ledger.sqlite");
    // Another writer makes the next insert fail (a stand-in for a disk error).
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_requests BEFORE INSERT ON http_requests
             BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END;",
        )
        .unwrap();
    let r = record("will-fail", Some("org-a"), Some("alice"));
    assert_eq!(
        l.record_request(1, &r, Some("alice".into()), None),
        "queued"
    );
    for _ in 0..250 {
        if l.admin_status()["http_requests"]["commit_failed"] == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(l.admin_status()["http_requests"]["commit_failed"], 1);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TRIGGER fail_requests")
        .unwrap();
    let ok = record("after", Some("org-a"), Some("alice"));
    assert_eq!(
        l.record_request(2, &ok, Some("alice".into()), None),
        "queued"
    );
    l.shutdown();
    let db = rusqlite::Connection::open(&path).unwrap();
    let (gap, reason): (i64, String) = db
        .query_row(
            "SELECT gap_count, reason FROM ledger_events WHERE kind = 'ledger.request_gap'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((gap, reason.as_str()), (1, "commit_failed"));
    let stored: Vec<String> = db
        .prepare("SELECT request_id FROM http_requests")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(stored, ["after"]);
    // Tool-call coverage is not touched by request gaps.
    let tool_gaps: i64 = db
        .query_row(
            "SELECT count(*) FROM ledger_events WHERE kind = 'ledger.gap'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tool_gaps, 0);
}

// @lat: [[ledger#HTTP request records#Drops and failures are counted]]
#[cfg(feature = "ledger-test-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_request_queue_drops_records_and_counts_every_one() {
    let dir = tempfile::tempdir().unwrap();
    // Capacity 4: at most 2 request records queued; the writer is slowed.
    let l = Ledger::open(settings(dir.path(), 4, 300)).unwrap();
    let mut queued = 0;
    let mut dropped = 0;
    for n in 0..20u64 {
        let r = record(&format!("r{n}"), Some("org-a"), Some("alice"));
        match l.record_request(n + 1, &r, Some("alice".into()), None) {
            "queued" => queued += 1,
            "queue_full" => dropped += 1,
            other => panic!("{other}"),
        }
    }
    assert!(dropped > 0, "the request share of the queue filled");
    // Hub tool calls still have room: request records never take it all.
    let alice = amoeba::auth::Claims {
        sub: "alice".into(),
        org_id: Some("org-a".into()),
        kind: Some("use".into()),
        jti: "j".into(),
        ..Default::default()
    };
    let ev = amoeba::ledger::call_event(
        l.ingress(),
        &alice,
        "call_tool",
        &json!({"service":"stub","tool":"echo"}),
        "ok",
        None,
    );
    assert_ne!(l.record(ev).await.ack, "not_recorded");
    l.shutdown();
    let status = l.admin_status();
    assert_eq!(status["http_requests"]["committed"], queued);
    assert_eq!(status["http_requests"]["dropped_queue_full"], dropped);
    let db = rusqlite::Connection::open(dir.path().join("ledger.sqlite")).unwrap();
    let (rows, gaps): (i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM http_requests),
                    (SELECT coalesce(sum(gap_count), 0) FROM ledger_events WHERE kind = 'ledger.request_gap')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(rows + gaps, 20, "stored + counted drops = records");
}

// ---------------------------------------------------------------- application lifecycle

/// A schema 2 store as a schema 2 build wrote it: schema 2 SQL, a start and a clean
/// stop, and one request record.
fn v2_store(path: &str) {
    prerelease_store(path, 0);
    let c = rusqlite::Connection::open(path).unwrap();
    c.execute_batch(
        &amoeba::ledger::schema_sql(2)
            .unwrap()
            .replace(&amoeba::ledger::schema_sql(1).unwrap(), ""),
    )
    .unwrap();
    c.execute(
        "INSERT INTO http_requests (instance_id, record_seq, request_id, request_id_source, occurred_at_ms,
            time_trust, method, route, services, tools, status, outcome, total_ms, calls, environment, data_class)
         VALUES ('v2-instance', 1, 'v2-request', 'amoeba', 1500, 'witnessed', 'GET', 'proxy', '[]', '[]', 200,
            'ok', 3, 1, 'prerelease', 'synthetic_test')",
        [],
    )
    .unwrap();
    c.pragma_update(None, "user_version", 2).unwrap();
}

// @lat: [[ledger#Application lifecycle events#Migration from schema 2]]
#[cfg(unix)]
#[test]
fn schema_2_stores_migrate_to_3_keeping_requests_and_tool_events() {
    let dir = tempfile::tempdir().unwrap();
    let s = settings(dir.path(), 16, 0);
    v2_store(&s.path);
    set_mode(std::path::Path::new(&s.path), 0o644);
    let events = dump(&s.path, "ledger_events");
    let requests = dump(&s.path, "http_requests");
    assert_eq!(requests.len(), 1);
    let l = Ledger::open(s.clone()).unwrap();
    for f in ["", "-wal", "-shm"] {
        assert_eq!(
            mode_of(std::path::Path::new(&format!("{}{f}", s.path))),
            0o600,
            "{f}"
        );
    }
    l.shutdown();
    drop(l);
    assert_eq!(store_version(&s.path), amoeba::ledger::SCHEMA_VERSION);
    assert_eq!(dump(&s.path, "ledger_events")[..events.len()], events[..]);
    // The request row is kept; its new wake columns are empty.
    let after = dump(&s.path, "http_requests");
    assert_eq!(after.len(), 1);
    assert!(
        after[0].starts_with(&requests[0]),
        "{} / {}",
        after[0],
        requests[0]
    );
    assert!(after[0].ends_with("|Null|Null"), "{}", after[0]);
    assert!(dump(&s.path, "app_lifecycle_events").is_empty());
    let fresh = tempfile::tempdir().unwrap();
    let f = settings(fresh.path(), 16, 0);
    open_and_close(&f).unwrap();
    assert_eq!(objects(&s.path), objects(&f.path));
    // A store that says 2 but already has schema 3 objects is refused as is.
    let d = tempfile::tempdir().unwrap();
    let s2 = settings(d.path(), 16, 0);
    open_and_close(&s2).unwrap();
    {
        let c = rusqlite::Connection::open(&s2.path).unwrap();
        c.pragma_update(None, "journal_mode", "DELETE").unwrap();
        c.pragma_update(None, "user_version", 2).unwrap();
    }
    let bytes = std::fs::read(&s2.path).unwrap();
    let e = open_and_close(&s2).unwrap_err();
    assert!(
        e.contains("objects differ") && e.contains("not changed"),
        "{e}"
    );
    assert_eq!(std::fs::read(&s2.path).unwrap(), bytes);
}

fn lifecycle_rows(path: &std::path::Path) -> Vec<(String, String, Option<String>, Option<String>)> {
    let c = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    let mut stmt = c
        .prepare("SELECT app, kind || '/' || phase, operation_id, reason FROM app_lifecycle_events ORDER BY instance_id, instance_seq")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

// @lat: [[ledger#Application lifecycle events#Stored once, in order]]
#[test]
fn lifecycle_events_keep_their_order_and_survive_a_restart() {
    use amoeba::ledger::LifecycleEvent;
    let dir = tempfile::tempdir().unwrap();
    let l = Ledger::open(settings(dir.path(), 64, 0)).unwrap();
    let steps = [
        ("app.wake", "requested"),
        ("app.start", "requested"),
        ("app.start", "completed"),
        ("app.ready", "completed"),
        ("app.wake", "completed"),
    ];
    for (kind, phase) in steps {
        assert_eq!(
            l.record_lifecycle(LifecycleEvent::new("napper", &["org-a"], kind, phase).op("op-1")),
            "queued"
        );
    }
    l.shutdown();
    drop(l);
    let path = dir.path().join("ledger.sqlite");
    let before = lifecycle_rows(&path);
    let got: Vec<_> = before.iter().map(|r| r.1.as_str()).collect();
    assert_eq!(
        got,
        [
            "app.wake/requested",
            "app.start/requested",
            "app.start/completed",
            "app.ready/completed",
            "app.wake/completed"
        ]
    );
    // A clean restart keeps them as they were.
    let l = Ledger::open(settings(dir.path(), 64, 0)).unwrap();
    l.shutdown();
    assert_eq!(lifecycle_rows(&path), before);
    let db = rusqlite::Connection::open(&path).unwrap();
    let recovered: i64 = db
        .query_row(
            "SELECT count(*) FROM ledger_events WHERE kind = 'ledger.recovered'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(recovered, 0);
    assert!(
        db.execute("DELETE FROM app_lifecycle_events", []).is_err(),
        "append-only"
    );
    assert!(
        db.execute("UPDATE app_lifecycle_events SET phase = 'completed'", [])
            .is_err(),
        "append-only"
    );
}

// @lat: [[ledger#Application lifecycle events#Reading and isolation]]
#[test]
fn lifecycle_events_are_read_per_tenant_and_hide_other_tenants_requests() {
    use amoeba::ledger::LifecycleEvent;
    let dir = tempfile::tempdir().unwrap();
    let l = Ledger::open(settings(dir.path(), 64, 0)).unwrap();
    l.record_lifecycle(
        LifecycleEvent::new("a-app", &["org-a"], "app.wake", "requested")
            .request(Some("req-a".into()), Some("org-a".into())),
    );
    l.record_lifecycle(
        LifecycleEvent::new("b-app", &["org-b"], "app.wake", "requested")
            .request(Some("req-b".into()), Some("org-b".into())),
    );
    l.record_lifecycle(
        LifecycleEvent::new("shared", &[], "app.wake", "requested")
            .request(Some("req-shared-b".into()), Some("org-b".into())),
    );
    l.shutdown();
    let claims = |sub: &str, org: Option<&str>| amoeba::auth::Claims {
        sub: sub.into(),
        org_id: org.map(str::to_string),
        ..Default::default()
    };
    let read = |c: &amoeba::auth::Claims, admin: bool, shared: bool| -> Vec<(String, Value)> {
        l.read_lifecycle(c, admin, shared, None, 0, 50).unwrap()["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["app"].as_str().unwrap().to_string(),
                    i["request_id"].clone(),
                )
            })
            .collect()
    };
    let admin_a = claims("root", Some("org-a"));
    assert_eq!(
        read(&admin_a, true, false),
        [("a-app".into(), json!("req-a"))]
    );
    assert_eq!(
        read(&admin_a, true, true),
        [
            ("a-app".into(), json!("req-a")),
            ("shared".into(), Value::Null)
        ],
        "another tenant's request ID is hidden"
    );
    let admin_b = claims("root", Some("org-b"));
    assert_eq!(
        read(&admin_b, true, true),
        [
            ("b-app".into(), json!("req-b")),
            ("shared".into(), json!("req-shared-b"))
        ]
    );
    assert!(
        read(&claims("alice", Some("org-a")), false, true).is_empty(),
        "users get nothing"
    );
    assert!(
        read(&claims("root", None), true, true).is_empty(),
        "no org, nothing"
    );
    let one = l
        .read_lifecycle(&admin_b, true, true, Some("b-app"), 0, 50)
        .unwrap();
    assert_eq!(one["items"].as_array().unwrap().len(), 1);
}

// @lat: [[ledger#Application lifecycle events#Drops and failures are counted]]
#[test]
fn a_failed_lifecycle_commit_is_counted_and_written_as_a_gap() {
    use amoeba::ledger::LifecycleEvent;
    let dir = tempfile::tempdir().unwrap();
    let l = Ledger::open(settings(dir.path(), 64, 0)).unwrap();
    let path = dir.path().join("ledger.sqlite");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_lifecycle BEFORE INSERT ON app_lifecycle_events
             BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END;",
        )
        .unwrap();
    l.record_lifecycle(LifecycleEvent::new("napper", &[], "app.stop", "requested"));
    for _ in 0..250 {
        if l.admin_status()["lifecycle"]["commit_failed"] == 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(l.admin_status()["lifecycle"]["commit_failed"], 1);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TRIGGER fail_lifecycle")
        .unwrap();
    l.record_lifecycle(LifecycleEvent::new("napper", &[], "app.stop", "completed"));
    l.shutdown();
    assert_eq!(l.admin_status()["lifecycle"]["committed"], 1);
    let db = rusqlite::Connection::open(&path).unwrap();
    let (gap, reason): (i64, String) = db
        .query_row(
            "SELECT gap_count, reason FROM ledger_events WHERE kind = 'ledger.lifecycle_gap'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((gap, reason.as_str()), (1, "commit_failed"));
    let phases: Vec<String> = lifecycle_rows(&path).into_iter().map(|r| r.1).collect();
    assert_eq!(
        phases,
        ["app.stop/completed"],
        "the failed one is a gap, not a row"
    );
    assert_eq!(
        l.record_lifecycle(LifecycleEvent::new("napper", &[], "app.stop", "requested")),
        "writer_down"
    );
}

#[cfg(feature = "ledger-test-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lifecycle_events_cannot_crowd_out_tool_calls() {
    use amoeba::ledger::LifecycleEvent;
    let dir = tempfile::tempdir().unwrap();
    // Capacity 8: at most 4 request records and 2 lifecycle events queued.
    let l = Ledger::open(settings(dir.path(), 8, 300)).unwrap();
    let mut queued = 0;
    let mut dropped = 0;
    for _ in 0..20 {
        match l.record_lifecycle(LifecycleEvent::new("napper", &[], "app.wake", "requested")) {
            "queued" => queued += 1,
            "queue_full" => dropped += 1,
            other => panic!("{other}"),
        }
    }
    for n in 0..20u64 {
        let r = record(&format!("r{n}"), Some("org-a"), Some("alice"));
        l.record_request(n + 1, &r, Some("alice".into()), None);
    }
    assert!(dropped > 0, "the lifecycle share of the queue filled");
    let alice = amoeba::auth::Claims {
        sub: "alice".into(),
        org_id: Some("org-a".into()),
        kind: Some("use".into()),
        jti: "j".into(),
        ..Default::default()
    };
    let ev = amoeba::ledger::call_event(
        l.ingress(),
        &alice,
        "call_tool",
        &json!({"service":"stub","tool":"echo"}),
        "ok",
        None,
    );
    assert_ne!(
        l.record(ev).await.ack,
        "not_recorded",
        "a tool call still has room"
    );
    l.shutdown();
    let status = l.admin_status();
    assert_eq!(status["lifecycle"]["committed"], queued);
    assert_eq!(status["lifecycle"]["dropped_queue_full"], dropped);
    let db = rusqlite::Connection::open(dir.path().join("ledger.sqlite")).unwrap();
    let (rows, gaps): (i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM app_lifecycle_events),
                    (SELECT coalesce(sum(gap_count), 0) FROM ledger_events WHERE kind = 'ledger.lifecycle_gap')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(rows + gaps, 20, "stored + counted drops = events");
}
