//! Request records and `x-request-id`, end to end: the gateway router with
//! the `request_record` layer in front of a real upstream app.

use amoeba::apps::state::AppLifecycleState;
use amoeba::apps::tools::fingerprint;
use amoeba::auth::claims_map::{ClaimMapping, ClaimSettings, Preset};
use amoeba::auth::jwt::{local_engine, local_engine_with_revocation};
use amoeba::auth::revocation::RevocationStore;
use amoeba::auth::{AuthMode, Claims, JwtEngine};
use amoeba::metering::request_log::{
    IdSource, MAX_REQUEST_ID_LEN, META_CLIENT_REQUEST_ID, META_REQUEST_ID, McpCheck, McpReplies,
    NO_RESPONSE_STATUS, Outcome, REQUEST_ID_HEADER, Record, RequestLog, request_record,
};
use amoeba::routing::confirm::{ApprovalRequest, Approver, Begin, Mode, SelfConfirm, Verdict};
use amoeba::routing::hub;
use amoeba::routing::installed_mcp::mcp_handler;
use amoeba::routing::proxy::{proxy_handler, proxy_handler_root};
use amoeba::state::AppState;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;

const SECRET: &str = "test-request-log-secret";
/// What a caller sends as `x-request-id`.
const TRACE_ID: &str = "workflow-run-42:step.1";
const MODERN: &str = "2026-07-28";

async fn serve(app: Router) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

/// Every `x-request-id` the upstream app received, in order.
type Seen = Arc<Mutex<Vec<String>>>;

fn note(seen: &Seen, headers: &HeaderMap) {
    for value in headers.get_all(REQUEST_ID_HEADER) {
        seen.lock()
            .unwrap()
            .push(value.to_str().unwrap().to_string());
    }
}

fn tools() -> Vec<Value> {
    vec![
        json!({"name":"search_invoices","description":"Find invoices","inputSchema":{"type":"object"}}),
        json!({"name":"delete_invoice","description":"Delete an invoice","inputSchema":{"type":"object"}}),
    ]
}

/// The upstream app: plain HTTP routes and a stateless MCP server. It sets
/// its own `x-request-id`, which the gateway must not pass on.
fn upstream(seen: Seen, stream_gate: Arc<tokio::sync::Notify>) -> Router {
    let echo_seen = seen.clone();
    let mcp_seen = seen.clone();
    let scripted_seen = seen.clone();
    let mcp_gate = stream_gate.clone();
    Router::new()
        .route(
            "/scripted",
            post(move |headers: HeaderMap, body: Bytes| {
                let seen = scripted_seen.clone();
                async move {
                    note(&seen, &headers);
                    scripted_reply(serde_json::from_slice(&body).unwrap()).await
                }
            }),
        )
        .route(
            "/echo",
            any(move |headers: HeaderMap| {
                let seen = echo_seen.clone();
                async move {
                    note(&seen, &headers);
                    ([(REQUEST_ID_HEADER, "upstream-own-id")], "hello").into_response()
                }
            }),
        )
        .route(
            "/deny",
            get(|| async {
                (
                    StatusCode::FORBIDDEN,
                    [("x-amoeba-rejection-reason", "role")],
                    "the app said no",
                )
            }),
        )
        .route(
            "/stream",
            get(move || {
                let gate = stream_gate.clone();
                async move {
                    let events = async_stream_body(gate);
                    Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(events)
                        .unwrap()
                }
            }),
        )
        .route(
            "/mcp",
            post(move |headers: HeaderMap, Json(req): Json<Value>| {
                let seen = mcp_seen.clone();
                let gate = mcp_gate.clone();
                async move {
                    note(&seen, &headers);
                    let id = req["id"].clone();
                    let arguments = &req["params"]["arguments"];
                    if arguments["fail_over_sse"] == json!(true) {
                        let gate = (arguments["gate"] == json!(true)).then_some(gate);
                        return Response::builder()
                            .header("content-type", "text/event-stream")
                            .body(sse_error_body(id, gate))
                            .unwrap();
                    }
                    let result = match req["method"].as_str().unwrap_or_default() {
                        "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"finance","version":"1"}}),
                        "tools/list" => json!({"tools": tools()}),
                        "tools/call" => json!({"content":[{"type":"text","text":"ran"}]}),
                        _ => json!({}),
                    };
                    Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
                }
            }),
        )
}

/// One SSE event at once, the second only after `gate` is notified.
fn async_stream_body(gate: Arc<tokio::sync::Notify>) -> Body {
    let stream = futures_util::stream::unfold(0u8, move |step| {
        let gate = gate.clone();
        async move {
            match step {
                0 => Some((Ok::<_, std::io::Error>("data: first\n\n".to_string()), 1)),
                1 => {
                    gate.notified().await;
                    Some((Ok("data: second\n\n".to_string()), 2))
                }
                _ => None,
            }
        }
    });
    Body::from_stream(stream)
}

/// The progress event an MCP app streams before its answer.
const SSE_PROGRESS: &str = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progressToken\":1,\"progress\":1}}\n\n";

/// The JSON-RPC error an MCP app streams for request `id`, byte for byte.
fn sse_error_event(id: &Value) -> String {
    format!(
        "event: message\ndata: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32000,\"message\":\"ledger locked\"}}}}\n\n"
    )
}

/// A progress event, then the error; with a `gate`, the error waits for it.
fn sse_error_body(id: Value, gate: Option<Arc<tokio::sync::Notify>>) -> Body {
    let events = futures_util::stream::unfold(0u8, move |step| {
        let id = id.clone();
        let gate = gate.clone();
        async move {
            match step {
                0 => Some((Ok::<_, std::io::Error>(SSE_PROGRESS.to_string()), 1)),
                1 => {
                    if let Some(gate) = gate {
                        gate.notified().await;
                    }
                    Some((Ok(sse_error_event(&id)), 2))
                }
                _ => None,
            }
        }
    });
    Body::from_stream(events)
}

// ---- a scripted MCP app, for replies read through `/v1` ----

/// What the scripted app answers to one JSON-RPC request, picked by its
/// `params.arguments.reply`.
fn scripted_answer(req: &Value) -> Value {
    let id = req["id"].clone();
    match req["params"]["arguments"]["reply"].as_str().unwrap_or("ok") {
        "tool-error" | "chunked-error" => json!({"jsonrpc":"2.0","id":id,
            "result":{"isError":true,"content":[{"type":"text","text":"result-secret-222"}]}}),
        "rpc-error" => json!({"jsonrpc":"2.0","id":id,
            "error":{"code":-32602,"message":"unknown tool"}}),
        _ => json!({"jsonrpc":"2.0","id":id,
            "result":{"content":[{"type":"text","text":"result-secret-222"}]}}),
    }
}

/// A large tool error: read, it would count as an MCP error.
fn big_error(len: usize) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":7,"result":{{"isError":true,"content":[{{"type":"text","text":"{}"}}]}}}}"#,
        "x".repeat(len)
    )
}

/// The exact bytes the scripted app sends for `req`.
fn scripted_bytes(req: &Value) -> Vec<u8> {
    let reply = req["params"]["arguments"]["reply"].as_str().unwrap_or("ok");
    match (req, reply) {
        (Value::Array(batch), _) => {
            serde_json::to_vec(&batch.iter().map(scripted_answer).collect::<Vec<_>>()).unwrap()
        }
        (_, "malformed") => b"{not json".to_vec(),
        (_, "html") => b"<p>hello</p>".to_vec(),
        (_, "big") => big_error(1_200_000).into_bytes(),
        (_, "chunked-big") => big_error(1_400_000).into_bytes(),
        (_, "accepted") => Vec::new(),
        (_, "sse") => format!(
            "event: message
data: {}

",
            scripted_answer(&json!({"id":7,"params":{"arguments":{"reply":"rpc-error"}}}))
        )
        .into_bytes(),
        _ => serde_json::to_vec(&scripted_answer(req)).unwrap(),
    }
}

/// The scripted app's response: its bytes, with the headers the scenario
/// calls for (a length, none for chunked, or a stream).
async fn scripted_reply(req: Value) -> Response {
    let bytes = scripted_bytes(&req);
    let reply = req["params"]["arguments"]["reply"]
        .as_str()
        .unwrap_or("ok")
        .to_string();
    let json = |body: Body| {
        Response::builder()
            .header("content-type", "application/json")
            .body(body)
            .unwrap()
    };
    // Two chunks and no length: the body is read as it passes.
    let chunked = |bytes: Vec<u8>| {
        let half = bytes.len() / 2;
        let parts = vec![
            Ok::<_, std::io::Error>(bytes[..half].to_vec()),
            Ok(bytes[half..].to_vec()),
        ];
        Body::from_stream(futures_util::stream::iter(parts))
    };
    match reply.as_str() {
        "html" => Response::builder()
            .header("content-type", "text/html")
            .body(Body::from(bytes))
            .unwrap(),
        "accepted" => Response::builder()
            .status(StatusCode::ACCEPTED)
            .body(Body::empty())
            .unwrap(),
        "sse" => Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from(bytes))
            .unwrap(),
        "chunked-error" | "chunked-big" => json(chunked(bytes)),
        "slow-headers" => {
            tokio::time::sleep(Duration::from_secs(2)).await;
            json(Body::from(bytes))
        }
        // The first half, then nothing: the client leaves mid-body.
        "slow-body" => {
            let half = bytes[..bytes.len() / 2].to_vec();
            let stream = futures_util::stream::once(async move { Ok::<_, std::io::Error>(half) })
                .chain(futures_util::stream::pending());
            json(Body::from_stream(stream))
        }
        _ => json(Body::from(bytes)),
    }
}

use futures_util::StreamExt as _;

struct Gateway {
    port: u16,
    state: Arc<AppState>,
    seen: Seen,
    stream_gate: Arc<tokio::sync::Notify>,
    _dir: tempfile::TempDir,
}

async fn spawn() -> Gateway {
    spawn_with(Arc::new(local_engine(SECRET))).await
}

/// The gateway, verifying tokens with `engine`.
async fn spawn_with(engine: Arc<JwtEngine>) -> Gateway {
    unsafe { std::env::set_var("AMOEBA_READINESS_TIMEOUT_MS", "200") };
    let seen: Seen = Arc::default();
    let stream_gate = Arc::new(tokio::sync::Notify::new());
    let up = serve(upstream(seen.clone(), stream_gate.clone())).await;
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
    let running = json!({ "type": "vm", "ip": "127.0.0.1", "port": up, "cooldown_seconds": null });
    std::fs::write(
        &catalog,
        json!({
            "version": 1,
            "machines": { "local": { "type": "vm", "drivers": ["docker"], "resources": {} } },
            "services": {
                "web": {
                    "placement": running,
                    "container": { "image": "not-started-in-this-test" },
                    // `mcp:web` is what a service token for `web` holds.
                    "permissions": { "read": ["user", "mcp:web"], "add": ["user"] }
                },
                // Every `pay` call needs a confirmation first.
                "bank": {
                    "placement": running,
                    "container": { "image": "not-started-in-this-test" },
                    "interface": { "type": "mcp", "path": "/mcp" },
                    "permissions": { "add": ["analyst"] },
                    "flow": { "tools": { "pay": { "confirm": true } } }
                },
                "limited": {
                    "placement": running,
                    "container": { "image": "not-started-in-this-test" },
                    "permissions": { "read": ["user"] },
                    "rate_limit_per_minute": 1
                },
                "finance": {
                    "placement": running,
                    "container": { "image": "not-started-in-this-test" },
                    "interface": { "type": "mcp", "path": "/mcp" },
                    "permissions": { "add": ["analyst"], "tool:delete_invoice": ["admin"] },
                    "tools": { "approved": approved }
                },
                // An MCP app reached directly through `/v1`.
                "scripted": {
                    "placement": running,
                    "container": { "image": "not-started-in-this-test" },
                    "interface": { "type": "mcp", "path": "/scripted" },
                    "permissions": { "add": ["analyst"] }
                },
                // Asleep, and its image cannot start here.
                "sleepy": {
                    "placement": { "type": "vm", "ip": "127.0.0.1", "port": 1, "cooldown_seconds": 60 },
                    "container": { "image": "not-started-in-this-test" },
                    "permissions": { "read": ["user"] }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let state = AppState::new(
        catalog.to_str().unwrap(),
        "/nonexistent/users.json",
        engine,
        None,
    );
    state.confirm.set_mode(Mode::Ask);
    for name in ["web", "bank", "limited", "finance", "scripted", "sleepy"] {
        state.set_app_state(name, Arc::new(AppLifecycleState::ready()));
    }
    state.tool_index.update("finance", &tools());
    // The same layering as main.rs: the record layer outermost.
    let app = Router::new()
        .route("/healthz", get(amoeba::routing::health::healthz))
        .route("/mcp", post(mcp_handler))
        .route(hub::HUB_PATH, post(hub::handle))
        .route("/v1/:service_name/", any(proxy_handler_root))
        .route("/v1/:service_name/*subpath", any(proxy_handler))
        .with_state(state.clone())
        .fallback(|| async { "console" })
        .layer(middleware::from_fn_with_state(
            state.clone(),
            request_record,
        ));
    let port = serve(app).await;
    Gateway {
        port,
        state,
        seen,
        stream_gate,
        _dir: dir,
    }
}

fn token(roles: &[&str]) -> String {
    local_engine(SECRET)
        .issue_token(
            "alice",
            None,
            &roles.iter().map(|r| r.to_string()).collect::<Vec<_>>(),
            Duration::from_secs(600),
        )
        .unwrap()
}

/// A service token for `web`, as `POST /admin/apps/web/token` issues it.
fn service_token(request_id_authority: bool) -> String {
    local_engine(SECRET)
        .issue_service_token(
            "mcp:web",
            None,
            &["mcp:web".to_string()],
            Duration::from_secs(600),
            request_id_authority,
        )
        .unwrap()
        .0
}

/// A token with exactly these claims, signed with `secret`.
fn signed(secret: &str, claims: &Claims) -> String {
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        claims,
        &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()).unwrap(),
    )
    .unwrap()
}

fn in_ten_minutes() -> usize {
    (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 600) as usize
}

impl Gateway {
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn records(&self) -> Vec<Record> {
        self.state.requests.recent()
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    async fn get(&self, path: &str, token: Option<&str>, id: Option<&str>) -> reqwest::Response {
        let mut req = reqwest::Client::new().get(self.url(path));
        if let Some(token) = token {
            req = req.bearer_auth(token);
        }
        if let Some(id) = id {
            req = req.header(REQUEST_ID_HEADER, id);
        }
        req.send().await.unwrap()
    }

    async fn rpc(
        &self,
        path: &str,
        roles: &[&str],
        method: &str,
        params: Value,
    ) -> (String, Value) {
        self.rpc_as(TRACE_ID, path, roles, method, params).await
    }

    async fn rpc_as(
        &self,
        id: &str,
        path: &str,
        roles: &[&str],
        method: &str,
        params: Value,
    ) -> (String, Value) {
        let res = reqwest::Client::new()
            .post(self.url(path))
            .bearer_auth(token(roles))
            .header(REQUEST_ID_HEADER, id)
            .json(&json!({"jsonrpc":"2.0","id":7,"method":method,"params":params}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let id = only_id(res.headers());
        (id, res.json().await.unwrap())
    }
}

/// The response's one `x-request-id`.
fn only_id(headers: &reqwest::header::HeaderMap) -> String {
    let values: Vec<_> = headers.get_all(REQUEST_ID_HEADER).iter().collect();
    assert_eq!(values.len(), 1, "exactly one x-request-id: {values:?}");
    values[0].to_str().unwrap().to_string()
}

/// The one record written since `before` records.
fn one_new(gw: &Gateway, before: usize) -> Record {
    let records = gw.records();
    assert_eq!(
        records.len(),
        before + 1,
        "one record per request: {records:#?}"
    );
    records.last().unwrap().clone()
}

fn is_uuid_v4(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok_and(|u| u.get_version_num() == 4)
}

// @lat: [[gateway#Request records#Request IDs]]
#[tokio::test]
async fn amoeba_makes_every_id_and_keeps_a_callers_apart() {
    let gw = spawn().await;
    let user = token(&["user"]);

    // None sent: a UUID v4, the same one the app received.
    let res = gw.get("/v1/web/echo", Some(&user), None).await;
    assert_eq!(res.status(), StatusCode::OK);
    let id = only_id(res.headers());
    assert!(is_uuid_v4(&id), "{id}");
    assert_eq!(gw.seen(), std::slice::from_ref(&id));
    let record = gw.records().last().unwrap().clone();
    assert_eq!(record.request_id, id);
    assert_eq!(record.client_request_id, None);
    assert_eq!(record.request_id_source, IdSource::Amoeba);

    // A valid one cannot replace Amoeba's: it is kept as client_request_id,
    // and the app gets Amoeba's ID, never the caller's or its own.
    let res = gw.get("/v1/web/echo", Some(&user), Some(TRACE_ID)).await;
    let id = only_id(res.headers());
    assert_ne!(id, TRACE_ID);
    assert!(is_uuid_v4(&id), "{id}");
    assert_ne!(id, "upstream-own-id");
    assert_eq!(gw.seen().last().unwrap(), &id);
    assert!(!gw.seen().iter().any(|s| s == TRACE_ID));
    let record = gw.records().last().unwrap().clone();
    assert_eq!(record.request_id, id);
    assert_eq!(record.client_request_id.as_deref(), Some(TRACE_ID));
    assert_eq!(record.request_id_source, IdSource::Amoeba);

    // Invalid ones are dropped: a fresh ID, and no client_request_id.
    for bad in ["has space", "a\"quote", &"x".repeat(MAX_REQUEST_ID_LEN + 1)] {
        let res = gw.get("/v1/web/echo", Some(&user), Some(bad)).await;
        let id = only_id(res.headers());
        assert!(is_uuid_v4(&id), "{id}");
        assert_eq!(gw.seen().last().unwrap(), &id);
        assert_eq!(gw.records().last().unwrap().client_request_id, None);
    }

    // Two values: which one is meant is unclear, so neither is kept.
    let res = reqwest::Client::new()
        .get(gw.url("/v1/web/echo"))
        .bearer_auth(&user)
        .header(REQUEST_ID_HEADER, "one")
        .header(REQUEST_ID_HEADER, "two")
        .send()
        .await
        .unwrap();
    let id = only_id(res.headers());
    assert!(is_uuid_v4(&id), "{id}");
    assert_eq!(gw.seen().last().unwrap(), &id, "the app gets one ID");
    assert_eq!(gw.records().last().unwrap().client_request_id, None);
}

// @lat: [[gateway#Request records#Trusted services]]
#[tokio::test]
async fn only_a_trusted_service_token_sets_the_main_id() {
    let gw = spawn().await;

    // A service token an admin issued with request_id_authority: its ID is
    // the main one, end to end.
    let trusted = service_token(true);
    let res = gw.get("/v1/web/echo", Some(&trusted), Some(TRACE_ID)).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(only_id(res.headers()), TRACE_ID);
    assert_eq!(gw.seen().last().unwrap(), TRACE_ID);
    let record = gw.records().last().unwrap().clone();
    assert_eq!(record.request_id, TRACE_ID);
    assert_eq!(record.client_request_id, None);
    assert_eq!(record.request_id_source, IdSource::TrustedService);
    assert_eq!(record.caller.as_deref(), Some("mcp:web"));

    // Even a trusted service gets Amoeba's ID when it sends none, or an
    // invalid or repeated one.
    let res = gw.get("/v1/web/echo", Some(&trusted), None).await;
    assert!(is_uuid_v4(&only_id(res.headers())));
    let res = gw.get("/v1/web/echo", Some(&trusted), Some("bad id")).await;
    assert!(is_uuid_v4(&only_id(res.headers())));
    let res = reqwest::Client::new()
        .get(gw.url("/v1/web/echo"))
        .bearer_auth(&trusted)
        .header(REQUEST_ID_HEADER, "one")
        .header(REQUEST_ID_HEADER, "two")
        .send()
        .await
        .unwrap();
    assert!(is_uuid_v4(&only_id(res.headers())));

    // Tokens that are not trusted: the caller's ID stays client_request_id.
    let trusted_claims = || Claims {
        sub: "mcp:web".into(),
        roles: vec!["mcp:web".into()],
        exp: in_ten_minutes(),
        jti: "forged".into(),
        kind: Some("service".into()),
        request_id_authority: true,
        ..Default::default()
    };
    let delegated_from_trusted =
        amoeba::auth::delegation::issue(&trusted_claims(), "some-app", &["web".to_string()])
            .unwrap();
    let untrusted: Vec<(&str, String, StatusCode)> = vec![
        ("ordinary user", token(&["user"]), StatusCode::OK),
        (
            "service token without authority",
            service_token(false),
            StatusCode::OK,
        ),
        // Signed with another key: the claim means nothing.
        (
            "forged signature",
            signed("not-the-gateway-secret", &trusted_claims()),
            StatusCode::UNAUTHORIZED,
        ),
        // Validly signed, but a personal token is never trusted.
        (
            "personal token with the claim",
            signed(
                SECRET,
                &Claims {
                    kind: Some("use".into()),
                    roles: vec!["user".into()],
                    ..trusted_claims()
                },
            ),
            StatusCode::OK,
        ),
        // An app acting for a trusted caller does not inherit the trust.
        (
            "delegated from a trusted token",
            delegated_from_trusted,
            StatusCode::OK,
        ),
    ];
    for (what, bearer, status) in untrusted {
        let before = gw.records().len();
        let res = gw.get("/v1/web/echo", Some(&bearer), Some(TRACE_ID)).await;
        assert_eq!(res.status(), status, "{what}");
        let id = only_id(res.headers());
        assert_ne!(id, TRACE_ID, "{what}");
        assert!(is_uuid_v4(&id), "{what}: {id}");
        let record = one_new(&gw, before);
        assert_eq!(record.request_id, id, "{what}");
        assert_eq!(
            record.client_request_id.as_deref(),
            Some(TRACE_ID),
            "{what}"
        );
        assert_eq!(record.request_id_source, IdSource::Amoeba, "{what}");
    }

    // A header that claims trust, without the token, changes nothing.
    let res = reqwest::Client::new()
        .get(gw.url("/v1/web/echo"))
        .bearer_auth(token(&["user"]))
        .header(REQUEST_ID_HEADER, TRACE_ID)
        .header("x-amoeba-trusted-service", "workflow")
        .header("x-amoeba-request-id-authority", "true")
        .send()
        .await
        .unwrap();
    assert_ne!(only_id(res.headers()), TRACE_ID);
}

// @lat: [[gateway#Request records#Refusals are recorded]]
#[tokio::test]
async fn every_refusal_gets_an_id_and_exactly_one_record() {
    let gw = spawn().await;
    let user = token(&["user"]);
    let other = token(&["nobody"]);

    let cases: Vec<(&str, Option<&str>, StatusCode, &str)> = vec![
        (
            "/v1/missing/x",
            Some(&user),
            StatusCode::NOT_FOUND,
            "not-found",
        ),
        (
            "/v1/web/echo",
            None,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
        ),
        ("/v1/web/echo", Some(&other), StatusCode::FORBIDDEN, "role"),
        (
            "/v1/sleepy/x",
            Some(&user),
            StatusCode::SERVICE_UNAVAILABLE,
            "driver-start-failed",
        ),
    ];
    for (path, token, status, reason) in cases {
        let before = gw.records().len();
        let res = gw.get(path, token, Some(TRACE_ID)).await;
        assert_eq!(res.status(), status, "{path}");
        let id = only_id(res.headers());
        assert!(is_uuid_v4(&id), "{path}: {id}");
        let record = one_new(&gw, before);
        assert_eq!(record.request_id, id, "{path}");
        assert_eq!(
            record.client_request_id.as_deref(),
            Some(TRACE_ID),
            "{path}"
        );
        assert_eq!(record.outcome, Outcome::Rejected, "{path}");
        assert_eq!(record.reason.as_deref(), Some(reason), "{path}");
        assert_eq!(record.upstream_ms, None, "{path}: nothing was forwarded");
    }
    // The unknown service's name is the caller's, not a catalog entry.
    let not_found = &gw.records()[0];
    assert!(not_found.services.is_empty());
    // The role refusal names who was refused.
    assert_eq!(gw.records()[2].caller.as_deref(), Some("alice"));
    assert_eq!(gw.records()[2].services, ["web"]);
    // The failed start was timed.
    assert!(gw.records()[3].wake_ms.is_some());

    // Rate limit: the second call in a minute.
    let first = gw.get("/v1/limited/echo", Some(&user), None).await;
    assert_eq!(first.status(), StatusCode::OK);
    let before = gw.records().len();
    let second = gw.get("/v1/limited/echo", Some(&user), None).await;
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    only_id(second.headers());
    let record = one_new(&gw, before);
    assert_eq!(record.reason.as_deref(), Some("rate-limit"));

    // Probes and the console get the header but stay out of the log.
    let before = gw.records().len();
    for path in ["/healthz", "/index.html"] {
        let res = gw.get(path, None, Some(TRACE_ID)).await;
        assert!(is_uuid_v4(&only_id(res.headers())), "{path}");
    }
    assert_eq!(gw.records().len(), before);
}

// @lat: [[gateway#Request records#Outcomes]]
#[tokio::test]
async fn app_answers_are_told_from_gateway_refusals() {
    let gw = spawn().await;
    let user = token(&["user"]);

    let before = gw.records().len();
    let res = gw.get("/v1/web/echo", Some(&user), None).await;
    assert_eq!(res.status(), StatusCode::OK);
    let ok = one_new(&gw, before);
    assert_eq!(ok.outcome, Outcome::Ok);
    assert_eq!(ok.caller.as_deref(), Some("alice"));
    assert_eq!(ok.services, ["web"]);
    assert_eq!(ok.operation.as_deref(), Some("read"));
    assert_eq!(ok.calls, 1);
    assert!(ok.upstream_ms.is_some());
    assert_eq!(ok.wake_ms, None, "the app was awake");

    // The app's own 403 and rejection header: an app error, not a refusal.
    let before = gw.records().len();
    let res = gw.get("/v1/web/deny", Some(&user), None).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let denied = one_new(&gw, before);
    assert_eq!(denied.outcome, Outcome::AppError);
    assert_eq!(denied.reason, None);
}

// @lat: [[gateway#Request records#One record for MCP and hub calls]]
#[tokio::test]
async fn hub_and_mcp_calls_make_one_record_and_send_one_id() {
    let gw = spawn().await;

    // The hub: initialize and tools/call reach the app, both with the ID.
    let before = gw.records().len();
    let (id, ran) = gw
        .rpc(
            hub::HUB_PATH,
            &["analyst"],
            "tools/call",
            json!({"name":"call_tool","arguments":{"service":"finance","tool":"search_invoices"}}),
        )
        .await;
    assert!(is_uuid_v4(&id), "{id}");
    assert_eq!(ran["result"]["content"][0]["text"], "ran");
    // The hub's result names the request, in _meta; the tool's own content
    // is unchanged.
    assert_eq!(ran["result"]["_meta"][META_REQUEST_ID], json!(id));
    assert_eq!(ran["result"]["_meta"][META_CLIENT_REQUEST_ID], TRACE_ID);
    assert_eq!(ran["result"]["content"].as_array().unwrap().len(), 1);
    let record = one_new(&gw, before);
    assert_eq!(record.request_id, id);
    assert_eq!(record.client_request_id.as_deref(), Some(TRACE_ID));
    assert_eq!(record.route, "hub");
    assert_eq!(record.outcome, Outcome::Ok);
    assert_eq!(record.services, ["finance"]);
    assert_eq!(record.tools, ["search_invoices"]);
    assert!(
        record.calls >= 2,
        "initialize and tools/call: {}",
        record.calls
    );
    let seen = gw.seen();
    assert!(seen.len() >= 2);
    assert!(seen.iter().all(|s| *s == id), "{seen:?}");

    // A tool the caller may not call: HTTP 200, a tool error, and the
    // record says the gateway refused it and why.
    let before = gw.records().len();
    let (denied_id, denied) = gw
        .rpc(
            hub::HUB_PATH,
            &["analyst"],
            "tools/call",
            json!({"name":"call_tool","arguments":{"service":"finance","tool":"delete_invoice"}}),
        )
        .await;
    assert_eq!(denied["result"]["isError"], json!(true));
    assert_eq!(denied["result"]["_meta"][META_REQUEST_ID], json!(denied_id));
    let record = one_new(&gw, before);
    assert_eq!(record.outcome, Outcome::Rejected);
    assert_eq!(record.reason.as_deref(), Some("tool"));

    // An unknown method: HTTP 200 with a JSON-RPC error whose data names
    // the request, on the hub and on /mcp.
    for path in [hub::HUB_PATH, "/mcp"] {
        let before = gw.records().len();
        let (id, unknown) = gw.rpc(path, &["analyst"], "no/such", json!({})).await;
        let error = &unknown["error"];
        assert!(error["code"].is_i64(), "{path}: {unknown}");
        assert_eq!(error["data"]["request_id"], json!(id), "{path}: {unknown}");
        assert_eq!(error["data"]["client_request_id"], TRACE_ID, "{path}");
        let record = one_new(&gw, before);
        assert_eq!(record.request_id, id);
        assert_eq!(record.outcome, Outcome::McpError, "{path}");
        assert_eq!(record.reason.as_deref(), Some("jsonrpc-error"));
    }
    // A parse error, answered before any method runs, names the request
    // too; with no caller ID sent there is no client_request_id.
    let res = reqwest::Client::new()
        .post(gw.url(hub::HUB_PATH))
        .bearer_auth(token(&["analyst"]))
        .body("not json")
        .send()
        .await
        .unwrap();
    let id = only_id(res.headers());
    let parse: Value = res.json().await.unwrap();
    assert_eq!(parse["error"]["code"], -32700);
    assert_eq!(parse["error"]["data"]["request_id"], json!(id));
    assert!(parse["error"]["data"].get("client_request_id").is_none());

    // /mcp tools/list asks the app for its tools: one record, one ID.
    gw.seen.lock().unwrap().clear();
    let before = gw.records().len();
    let (id, list) = gw.rpc("/mcp", &["analyst"], "tools/list", json!({})).await;
    assert!(is_uuid_v4(&id));
    assert!(list["result"]["tools"].as_array().unwrap().len() > 1);
    // /mcp results pass through unchanged: only the hub adds _meta.
    assert!(list["result"].get("_meta").is_none());
    let record = one_new(&gw, before);
    assert_eq!(record.route, "mcp");
    assert_eq!(record.outcome, Outcome::Ok);
    assert_eq!(record.caller.as_deref(), Some("alice"));
    assert!(record.services.contains(&"finance".to_string()));
    let seen = gw.seen();
    assert!(!seen.is_empty());
    assert!(seen.iter().all(|s| *s == id), "{seen:?}");
}

// @lat: [[gateway#Request records#Streams are not held]]
#[tokio::test]
async fn a_stream_is_recorded_at_its_headers_and_not_buffered() {
    let gw = spawn().await;
    let before = gw.records().len();
    let mut res = gw
        .get("/v1/web/stream", Some(&token(&["user"])), Some(TRACE_ID))
        .await;
    assert_eq!(res.status(), StatusCode::OK);
    let id = only_id(res.headers());
    assert!(is_uuid_v4(&id), "{id}");

    // The first event arrives while the app still holds the second.
    let first = tokio::time::timeout(Duration::from_secs(5), res.chunk())
        .await
        .expect("the first event is not held back")
        .unwrap()
        .unwrap();
    assert_eq!(&first[..], b"data: first\n\n");
    // The record is already written, before the stream ends.
    let record = one_new(&gw, before);
    assert_eq!(record.outcome, Outcome::Ok);

    gw.stream_gate.notify_one();
    let second = res.chunk().await.unwrap().unwrap();
    assert_eq!(&second[..], b"data: second\n\n");
}

/// Collects what the JSON log writes.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// One JSON log for the whole test binary: a per-test (thread-local)
/// subscriber misses events while other tests log at the same time.
fn captured_log() -> Captured {
    static LOG: std::sync::OnceLock<Captured> = std::sync::OnceLock::new();
    LOG.get_or_init(|| {
        let log = Captured::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("one global subscriber");
        log
    })
    .clone()
}

// @lat: [[gateway#Request records#No secrets]]
#[tokio::test]
async fn records_and_log_lines_hold_no_secrets() {
    let log = captured_log();

    let gw = spawn().await;
    let user = token(&["user"]);
    let res = reqwest::Client::new()
        .post(gw.url("/v1/web/echo?api_key=query-secret-123"))
        .bearer_auth(&user)
        .header("x-api-key", "header-secret-456")
        .header(REQUEST_ID_HEADER, "secrets-test-http")
        .body(r#"{"password":"body-secret-789"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let http_id = only_id(res.headers());
    // An MCP call with arguments.
    let (mcp_id, _) = gw
        .rpc_as(
            "secrets-test-mcp",
            hub::HUB_PATH,
            &["analyst"],
            "tools/call",
            json!({"name":"call_tool","arguments":{"service":"finance","tool":"search_invoices",
                "arguments":{"customer":"argument-secret-000"}}}),
        )
        .await;
    // A trusted service's call: its token is checked by the record layer too.
    let trusted = service_token(true);
    let res = gw
        .get("/v1/web/echo", Some(&trusted), Some("secrets-test-trusted"))
        .await;
    assert_eq!(only_id(res.headers()), "secrets-test-trusted");

    let records = serde_json::to_string(&gw.records()).unwrap();
    let lines = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    for secret in [
        user.as_str(),
        trusted.as_str(),
        "query-secret-123",
        "header-secret-456",
        "body-secret-789",
        "argument-secret-000",
    ] {
        assert!(!records.contains(secret), "record holds {secret}");
        assert!(!lines.contains(secret), "log holds {secret}");
    }
    // One amoeba_request line per request, with the caller's own ID beside
    // Amoeba's, and the usage line still there with the main ID.
    for (id, client) in [
        (http_id.as_str(), Some("secrets-test-http")),
        (mcp_id.as_str(), Some("secrets-test-mcp")),
        ("secrets-test-trusted", None),
    ] {
        let ours: Vec<_> = lines.lines().filter(|l| l.contains(id)).collect();
        if let Some(client) = client {
            let line = ours
                .iter()
                .find(|l| l.contains(r#""target":"amoeba_request""#))
                .unwrap_or_else(|| panic!("{id}: {ours:#?}"));
            assert!(
                line.contains(&format!(r#""client_request_id":"{client}""#)),
                "{line}"
            );
        }
        let requests = ours
            .iter()
            .filter(|l| l.contains(r#""target":"amoeba_request""#))
            .count();
        assert_eq!(requests, 1, "{id}: {ours:#?}");
        assert!(
            ours.iter()
                .any(|l| l.contains(r#""target":"amoeba_usage_telemetry""#)),
            "{id}: {ours:#?}"
        );
    }
}

// @lat: [[gateway#Request records#Bounded log]]
#[test]
fn the_log_keeps_only_the_newest_records() {
    let log = RequestLog::with_capacity(3);
    for n in 0..5 {
        log.push(Record {
            request_id: format!("r{n}"),
            client_request_id: None,
            request_id_source: IdSource::Amoeba,
            at_ms: n,
            method: "GET".into(),
            route: "proxy",
            caller: None,
            org: None,
            services: vec![],
            operation: None,
            tools: vec![],
            status: 200,
            outcome: Outcome::Ok,
            reason: None,
            wake_ms: None,
            upstream_ms: None,
            total_ms: 0,
            calls: 1,
            mcp_check: None,
            mcp_replies: None,
            ledger: None,
            wake_id: None,
            wake_joined: None,
        });
    }
    let ids: Vec<_> = log.recent().into_iter().map(|r| r.request_id).collect();
    assert_eq!(ids, ["r2", "r3", "r4"]);
    assert_eq!(log.capacity(), 3);
}

static BUILT_IN: SelfConfirm = SelfConfirm;

/// An approver that answers as the built-in one does and keeps what the
/// approval hook was given, as an external approver would see it.
#[derive(Default)]
struct Recorder {
    begun: Mutex<Vec<ApprovalRequest>>,
    decided: Mutex<Vec<ApprovalRequest>>,
}

impl Approver for Recorder {
    fn name(&self) -> &str {
        "recorder"
    }

    fn begin<'a>(
        &'a self,
        request: &'a ApprovalRequest,
    ) -> futures_util::future::BoxFuture<'a, Begin> {
        self.begun.lock().unwrap().push(request.clone());
        BUILT_IN.begin(request)
    }

    fn decide<'a>(
        &'a self,
        request: &'a ApprovalRequest,
        ticket: Option<&'a str>,
        answer: &'a Value,
    ) -> futures_util::future::BoxFuture<'a, Verdict> {
        self.decided.lock().unwrap().push(request.clone());
        BUILT_IN.decide(request, ticket, answer)
    }
}

/// A 2026-07-28 hub `tools/call` from a client that can be asked, sending
/// `x-request-id: client_id`. Returns the response's ID and body.
async fn modern_hub_call(gw: &Gateway, client_id: &str, mut params: Value) -> (String, Value) {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": MODERN,
        "io.modelcontextprotocol/clientCapabilities": {"elicitation": {}}
    });
    let res = reqwest::Client::new()
        .post(gw.url(hub::HUB_PATH))
        .bearer_auth(token(&["analyst"]))
        .header(REQUEST_ID_HEADER, client_id)
        .header("mcp-protocol-version", MODERN)
        .header("mcp-method", "tools/call")
        .header("mcp-name", params["name"].as_str().unwrap())
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":params}))
        .send()
        .await
        .unwrap();
    let id = only_id(res.headers());
    (id, res.json().await.unwrap())
}

// @lat: [[gateway#Request records#Approvals carry the ID]]
#[tokio::test]
async fn an_approval_carries_the_ids_of_the_call_it_approved() {
    let gw = spawn().await;
    let recorder = Arc::new(Recorder::default());
    gw.state.confirm.set_approver(recorder.clone());
    let params = json!({"name": "call_tool", "arguments": {
        "service": "bank", "tool": "pay", "arguments": {"amount": 120}}});

    // First attempt: the approver is asked with this request's ID, and the
    // client sees the same ID on the question.
    let (asked_id, asked) = modern_hub_call(&gw, "agent-ask", params.clone()).await;
    assert_eq!(asked["result"]["resultType"], "input_required", "{asked}");
    assert_eq!(asked["result"]["_meta"][META_REQUEST_ID], json!(asked_id));
    {
        let begun = recorder.begun.lock().unwrap();
        assert_eq!(begun.len(), 1);
        assert_eq!(begun[0].request_id.as_deref(), Some(asked_id.as_str()));
        assert_eq!(begun[0].asked_request_id, None);
    }
    assert!(gw.seen().is_empty(), "nothing reached the app yet");

    // The retry with a yes: a new request, which the approver sees together
    // with the request that asked; that new ID is what the app receives.
    let mut again = params.clone();
    again["requestState"] = asked["result"]["requestState"].clone();
    again["inputResponses"] =
        json!({"confirm": {"action": "accept", "content": {"confirm": true}}});
    let (ran_id, ran) = modern_hub_call(&gw, "agent-retry", again).await;
    assert_eq!(ran["result"]["content"][0]["text"], "ran", "{ran}");
    assert_ne!(ran_id, asked_id);
    {
        let decided = recorder.decided.lock().unwrap();
        assert_eq!(decided.len(), 1);
        assert_eq!(decided[0].request_id.as_deref(), Some(ran_id.as_str()));
        assert_eq!(
            decided[0].asked_request_id.as_deref(),
            Some(asked_id.as_str())
        );
    }
    let seen = gw.seen();
    assert!(!seen.is_empty());
    assert!(seen.iter().all(|s| *s == ran_id), "{seen:?}");

    // The approval records (GET /admin/flow) carry the same IDs.
    let (_, events) = gw.state.flow.snapshot();
    let outcomes: Vec<_> = events
        .iter()
        .map(|e| (e.outcome, e.request_id.clone(), e.asked_request_id.clone()))
        .collect();
    assert_eq!(
        outcomes,
        [
            ("asked", Some(asked_id.clone()), None),
            ("confirmed", Some(ran_id.clone()), Some(asked_id.clone())),
        ]
    );

    // Each HTTP request made one record, with the agent's own ID beside it.
    let records = gw.records();
    let asked_record = records.iter().find(|r| r.request_id == asked_id).unwrap();
    assert_eq!(asked_record.client_request_id.as_deref(), Some("agent-ask"));
    let ran_record = records.iter().find(|r| r.request_id == ran_id).unwrap();
    assert_eq!(ran_record.client_request_id.as_deref(), Some("agent-retry"));
    assert_eq!(ran_record.outcome, Outcome::Ok);
    assert_eq!(records.len(), 2, "{records:#?}");

    // A state from another round cannot be replayed to name another call:
    // it is single use, and refused with -32602 carrying the request ID.
    let mut replay = params;
    replay["requestState"] = asked["result"]["requestState"].clone();
    replay["inputResponses"] =
        json!({"confirm": {"action": "accept", "content": {"confirm": true}}});
    let (replay_id, replayed) = modern_hub_call(&gw, "agent-replay", replay).await;
    assert_eq!(replayed["error"]["code"], -32602, "{replayed}");
    assert_eq!(replayed["error"]["data"]["request_id"], json!(replay_id));
    assert_eq!(recorder.decided.lock().unwrap().len(), 1);
}

// ---- JWKS mode: what an IdP token can and cannot do to the ID ----

const IDP_ISSUER: &str = "https://idp.example.test";
const IDP_AUDIENCE: &str = "amoeba";
const IDP_KID: &str = "mock-idp-key";

/// A synthetic Ed25519 key, built like the mock IdP's in tests/identity.rs.
/// No real provider's key or account is involved.
fn idp_signer() -> (jsonwebtoken::EncodingKey, Value) {
    use base64::Engine;
    let seed = [11u8; 32];
    // PKCS#8 for an Ed25519 private key: a fixed prefix and the seed.
    let mut der = vec![
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    der.extend_from_slice(&seed);
    let public = ed25519_dalek::SigningKey::from_bytes(&seed)
        .verifying_key()
        .to_bytes();
    let jwk = json!({
        "kty": "OKP", "crv": "Ed25519", "alg": "EdDSA", "use": "sig", "kid": IDP_KID,
        "x": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(public),
    });
    (jsonwebtoken::EncodingKey::from_ed_der(&der), jwk)
}

/// A token the mock IdP signed, with exactly these claims.
fn idp_token(claims: &Value) -> String {
    let header = jsonwebtoken::Header {
        kid: Some(IDP_KID.into()),
        ..jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA)
    };
    jsonwebtoken::encode(&header, claims, &idp_signer().0).unwrap()
}

/// JWKS mode trusting only the mock IdP's key, with the generic claim preset.
fn jwks_engine() -> Arc<JwtEngine> {
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::EdDSA);
    validation.set_issuer(&[IDP_ISSUER]);
    validation.set_audience(&[IDP_AUDIENCE]);
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);
    let keys: jsonwebtoken::jwk::JwkSet =
        serde_json::from_value(json!({ "keys": [idp_signer().1] })).unwrap();
    Arc::new(JwtEngine {
        mode: AuthMode::Jwks {
            jwks_url: "unused".into(),
            cached_keys: Arc::new(tokio::sync::RwLock::new(keys)),
            mapping: Arc::new(ClaimMapping::new(
                Preset::Generic,
                &ClaimSettings::default(),
                Some(IDP_AUDIENCE),
            )),
        },
        validation,
        revocation_store: Some(RevocationStore::new()),
    })
}

// @lat: [[gateway#Request records#IdP tokens cannot claim authority]]
#[tokio::test]
async fn an_idp_token_cannot_claim_request_id_authority() {
    let engine = jwks_engine();
    let gw = spawn_with(engine.clone()).await;

    // Correctly signed by the IdP, and claiming what only Amoeba's own
    // trusted service tokens carry.
    let forged = idp_token(&json!({
        "iss": IDP_ISSUER, "aud": IDP_AUDIENCE, "sub": "ext-user",
        "roles": ["user"], "exp": in_ten_minutes(),
        "kind": "service", "request_id_authority": true,
    }));

    // The token verifies, but Amoeba reads only the mapped claims: the
    // authority claim and the token kind are not taken from an IdP.
    let claims = engine
        .verify_token(&forged)
        .await
        .expect("the mock IdP's token verifies");
    assert_eq!(claims.sub, "ext-user");
    assert_eq!(claims.roles, ["user"]);
    assert!(!claims.request_id_authority);
    assert_eq!(claims.kind, None);
    assert!(!claims.may_set_request_id());

    // Authenticated end to end, yet the caller's ID stays client_request_id
    // and the app gets Amoeba's.
    let before = gw.records().len();
    let res = gw.get("/v1/web/echo", Some(&forged), Some(TRACE_ID)).await;
    assert_eq!(res.status(), StatusCode::OK);
    let id = only_id(res.headers());
    assert!(is_uuid_v4(&id), "{id}");
    assert_ne!(id, TRACE_ID);
    assert_eq!(gw.seen().last().unwrap(), &id);
    assert!(!gw.seen().iter().any(|s| s == TRACE_ID));
    let record = one_new(&gw, before);
    assert_eq!(record.request_id, id);
    assert_eq!(record.client_request_id.as_deref(), Some(TRACE_ID));
    assert_eq!(record.request_id_source, IdSource::Amoeba);
    assert_eq!(record.caller.as_deref(), Some("ext-user"));

    // No other elevation: an app its roles do not reach stays refused.
    let before = gw.records().len();
    let res = gw.get("/v1/bank/echo", Some(&forged), Some(TRACE_ID)).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(is_uuid_v4(&only_id(res.headers())));
    let record = one_new(&gw, before);
    assert_eq!(record.outcome, Outcome::Rejected);
    assert_eq!(record.request_id_source, IdSource::Amoeba);

    // In JWKS mode Amoeba's own trusted service token does not verify at
    // all: it is refused, and its ID is not used.
    let before = gw.records().len();
    let res = gw
        .get("/v1/web/echo", Some(&service_token(true)), Some(TRACE_ID))
        .await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let id = only_id(res.headers());
    assert!(is_uuid_v4(&id), "{id}");
    let record = one_new(&gw, before);
    assert_eq!(record.request_id, id);
    assert_eq!(record.request_id_source, IdSource::Amoeba);
    assert_eq!(record.outcome, Outcome::Rejected);
}

// ---- an MCP app's JSON-RPC error, streamed as SSE ----

// @lat: [[gateway#Request records#Streamed MCP errors keep their bytes]]
#[tokio::test]
async fn an_sse_jsonrpc_error_keeps_its_bytes_and_the_request_id() {
    let gw = spawn().await;
    let call = |arguments: Value| {
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call",
               "params":{"name":"search_invoices","arguments":arguments}})
    };

    // The app's own MCP endpoint, through the proxy: the stream reaches the
    // client as the app sent it, one event at a time.
    let before = gw.records().len();
    let mut res = reqwest::Client::new()
        .post(gw.url("/v1/finance/mcp"))
        .bearer_auth(token(&["analyst"]))
        .header(REQUEST_ID_HEADER, TRACE_ID)
        .header("accept", "application/json, text/event-stream")
        .json(&call(json!({"fail_over_sse": true, "gate": true})))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(
        res.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let id = only_id(res.headers());
    assert!(is_uuid_v4(&id), "{id}");
    assert_eq!(gw.seen().last().unwrap(), &id);

    // The progress event arrives while the app still holds the error, and
    // the record is already written.
    let first = tokio::time::timeout(Duration::from_secs(5), res.chunk())
        .await
        .expect("the first event is not held back")
        .unwrap()
        .unwrap();
    assert_eq!(&first[..], SSE_PROGRESS.as_bytes());
    let record = one_new(&gw, before);
    assert_eq!(record.request_id, id);
    assert_eq!(record.client_request_id.as_deref(), Some(TRACE_ID));
    assert_eq!(record.route, "proxy");

    // The error event is passed on byte for byte: no ID is written into it.
    gw.stream_gate.notify_one();
    let mut rest = Vec::new();
    while let Some(chunk) = res.chunk().await.unwrap() {
        rest.extend_from_slice(&chunk);
    }
    assert_eq!(String::from_utf8(rest).unwrap(), sse_error_event(&json!(7)));

    // Amoeba's own /mcp reads the app's stream to its end and answers in
    // JSON: the error comes back as a tool error, under the same one ID.
    gw.seen.lock().unwrap().clear();
    let before = gw.records().len();
    let (id, reply) = gw
        .rpc(
            "/mcp",
            &["analyst"],
            "tools/call",
            json!({"name":"finance__search_invoices","arguments":{"fail_over_sse": true}}),
        )
        .await;
    assert!(is_uuid_v4(&id), "{id}");
    assert_eq!(reply["result"]["isError"], json!(true), "{reply}");
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("ledger locked"), "{text}");
    assert!(reply.get("error").is_none(), "{reply}");
    assert!(reply["result"].get("_meta").is_none(), "{reply}");
    let record = one_new(&gw, before);
    assert_eq!(record.request_id, id);
    assert_eq!(record.client_request_id.as_deref(), Some(TRACE_ID));
    assert_eq!(record.route, "mcp");
    assert_eq!(record.outcome, Outcome::McpError);
    assert_eq!(record.reason.as_deref(), Some("tool-error"));
    let seen = gw.seen();
    assert!(!seen.is_empty());
    assert!(seen.iter().all(|s| *s == id), "{seen:?}");
}

// ---- MCP replies read through `/v1` ----

/// A JSON-RPC `tools/call` naming the scripted reply.
fn scripted_call(id: u64, reply: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
           "params":{"name":"lookup","arguments":{"reply":reply,"customer":"argument-secret-111"}}})
}

/// The one record written since `before`, waiting for it: a read MCP reply
/// is recorded once its body has passed, just after the client has it.
async fn wait_new(gw: &Gateway, before: usize) -> Record {
    for _ in 0..250 {
        if gw.records().len() > before {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    one_new(gw, before)
}

/// Sends `body` to the scripted app through `/v1`; returns the response's
/// status, its one ID, its exact bytes and the record.
async fn scripted(gw: &Gateway, body: &Value) -> (StatusCode, String, Vec<u8>, Record) {
    let before = gw.records().len();
    let res = reqwest::Client::new()
        .post(gw.url("/v1/scripted/scripted"))
        .bearer_auth(token(&["analyst"]))
        .header(REQUEST_ID_HEADER, TRACE_ID)
        .header("accept", "application/json, text/event-stream")
        .json(body)
        .send()
        .await
        .unwrap();
    let status = res.status();
    let id = only_id(res.headers());
    let bytes = res.bytes().await.unwrap().to_vec();
    let record = wait_new(gw, before).await;
    (status, id, bytes, record)
}

fn counts(batch: bool, replies: u32, jsonrpc_errors: u32, tool_errors: u32) -> Option<McpReplies> {
    Some(McpReplies {
        batch,
        replies,
        jsonrpc_errors,
        tool_errors,
    })
}

/// A scripted call and what its record must say.
type Case = (
    Value,
    u16,
    Outcome,
    Option<&'static str>,
    McpCheck,
    Option<McpReplies>,
);

// @lat: [[gateway#Request records#MCP replies through v1 are read]]
#[tokio::test]
async fn direct_mcp_replies_are_read_without_changing_their_bytes() {
    let gw = spawn().await;
    // (request, status, outcome, reason, check, counts)
    let cases: Vec<Case> = vec![
        (
            scripted_call(7, "ok"),
            200,
            Outcome::Ok,
            None,
            McpCheck::Checked,
            counts(false, 1, 0, 0),
        ),
        (
            scripted_call(7, "tool-error"),
            200,
            Outcome::McpError,
            Some("tool-error"),
            McpCheck::Checked,
            counts(false, 1, 0, 1),
        ),
        (
            scripted_call(7, "rpc-error"),
            200,
            Outcome::McpError,
            Some("jsonrpc-error"),
            McpCheck::Checked,
            counts(false, 1, 1, 0),
        ),
        // Chunked, with no length: read as it passes.
        (
            scripted_call(7, "chunked-error"),
            200,
            Outcome::McpError,
            Some("tool-error"),
            McpCheck::Checked,
            counts(false, 1, 0, 1),
        ),
        // Not read: the result is unknown, so never a verified success.
        (
            scripted_call(7, "malformed"),
            200,
            Outcome::Ok,
            None,
            McpCheck::NotJsonrpc,
            None,
        ),
        (
            scripted_call(7, "html"),
            200,
            Outcome::Ok,
            None,
            McpCheck::NotJsonrpc,
            None,
        ),
        (
            scripted_call(7, "big"),
            200,
            Outcome::Ok,
            None,
            McpCheck::TooLarge,
            None,
        ),
        (
            scripted_call(7, "chunked-big"),
            200,
            Outcome::Ok,
            None,
            McpCheck::TooLarge,
            None,
        ),
        (
            scripted_call(7, "sse"),
            200,
            Outcome::Ok,
            None,
            McpCheck::Stream,
            None,
        ),
        (
            scripted_call(7, "accepted"),
            202,
            Outcome::Ok,
            None,
            McpCheck::NoReply,
            None,
        ),
    ];
    for (body, status, outcome, reason, check, replies) in cases {
        let label = body["params"]["arguments"]["reply"].clone();
        let seen_before = gw.seen().len();
        let (got_status, id, bytes, record) = scripted(&gw, &body).await;
        assert_eq!(got_status.as_u16(), status, "{label}");
        // Byte for byte what the app sent: no ID is written into the body.
        assert!(bytes == scripted_bytes(&body), "{label}: body changed");
        assert!(is_uuid_v4(&id), "{label}: {id}");
        assert_eq!(record.request_id, id, "{label}");
        assert_eq!(
            record.client_request_id.as_deref(),
            Some(TRACE_ID),
            "{label}"
        );
        assert_eq!(
            &gw.seen()[seen_before..],
            std::slice::from_ref(&id),
            "{label}: one ID upstream"
        );
        assert_eq!(record.route, "proxy", "{label}");
        assert_eq!(record.services, ["scripted"], "{label}");
        assert_eq!(record.tools, ["lookup"], "{label}");
        assert_eq!(record.status, status, "{label}");
        assert_eq!(record.outcome, outcome, "{label}");
        assert_eq!(record.reason.as_deref(), reason, "{label}");
        assert_eq!(record.mcp_check, Some(check), "{label}");
        assert_eq!(record.mcp_replies, replies, "{label}");
        assert_eq!(record.calls, 1, "{label}");
        assert!(record.upstream_ms.is_some(), "{label}");
        assert_eq!(record.wake_ms, None, "{label}: the app was awake");
    }
}

// @lat: [[gateway#Request records#Batches]]
#[tokio::test]
async fn batch_replies_tell_mixed_results_apart() {
    let gw = spawn().await;
    let batch = |replies: &[&str]| {
        Value::Array(
            replies
                .iter()
                .enumerate()
                .map(|(i, r)| scripted_call(i as u64 + 1, r))
                .collect(),
        )
    };
    for (replies, outcome, reason, found) in [
        (vec!["ok", "ok"], Outcome::Ok, None, counts(true, 2, 0, 0)),
        (
            vec!["ok", "tool-error", "rpc-error"],
            Outcome::McpError,
            Some("batch-partial"),
            counts(true, 3, 1, 1),
        ),
        (
            vec!["rpc-error", "rpc-error"],
            Outcome::McpError,
            Some("jsonrpc-error"),
            counts(true, 2, 2, 0),
        ),
        (
            vec!["tool-error", "rpc-error"],
            Outcome::McpError,
            Some("batch-error"),
            counts(true, 2, 1, 1),
        ),
    ] {
        let body = batch(&replies);
        let (status, id, bytes, record) = scripted(&gw, &body).await;
        assert_eq!(status, StatusCode::OK, "{replies:?}");
        assert!(bytes == scripted_bytes(&body), "{replies:?}: body changed");
        assert_eq!(record.request_id, id);
        assert_eq!(record.outcome, outcome, "{replies:?}");
        assert_eq!(record.reason.as_deref(), reason, "{replies:?}");
        assert_eq!(record.mcp_check, Some(McpCheck::Checked), "{replies:?}");
        assert_eq!(record.mcp_replies, found, "{replies:?}");
        assert_eq!(record.calls, 1, "one HTTP request, one call");
    }
}

// @lat: [[gateway#Request records#MCP replies through v1 are read]]
#[tokio::test]
async fn refusals_and_other_routes_are_not_read() {
    let gw = spawn().await;
    // No token, and a role without access: the gateway refuses, the app is
    // not reached, and the record says why without an MCP check.
    for (token, status, reason) in [
        (None, 401, "unauthorized"),
        (Some(token(&["user"])), 403, "role"),
    ] {
        let before = gw.records().len();
        let seen = gw.seen().len();
        let mut req = reqwest::Client::new()
            .post(gw.url("/v1/scripted/scripted"))
            .header(REQUEST_ID_HEADER, TRACE_ID)
            .json(&scripted_call(7, "tool-error"));
        if let Some(token) = &token {
            req = req.bearer_auth(token);
        }
        let res = req.send().await.unwrap();
        assert_eq!(res.status().as_u16(), status);
        let id = only_id(res.headers());
        let record = one_new(&gw, before);
        assert_eq!(record.request_id, id);
        assert_eq!(record.outcome, Outcome::Rejected);
        assert_eq!(record.reason.as_deref(), Some(reason));
        assert_eq!(record.mcp_check, None);
        assert_eq!(gw.seen().len(), seen, "the app was not reached");
    }
    // A plain app's reply is never read, and is recorded at its headers.
    let before = gw.records().len();
    let res = gw.get("/v1/web/echo", Some(&token(&["user"])), None).await;
    assert_eq!(res.status(), StatusCode::OK);
    let record = one_new(&gw, before);
    assert_eq!(record.outcome, Outcome::Ok);
    assert_eq!(record.mcp_check, None);
    // The hub's reply is built in memory and checked as before.
    let before = gw.records().len();
    let (_, reply) = gw
        .rpc(
            hub::HUB_PATH,
            &["analyst"],
            "tools/call",
            json!({"name":"call_tool","arguments":{"service":"finance","tool":"search_invoices","arguments":{}}}),
        )
        .await;
    assert!(reply.get("result").is_some(), "{reply}");
    let record = one_new(&gw, before);
    assert_eq!(record.outcome, Outcome::Ok);
    assert_eq!(record.mcp_check, Some(McpCheck::Checked));
    assert_eq!(record.mcp_replies, counts(false, 1, 0, 0));
}

// @lat: [[gateway#Request records#Requests that end without a response]]
#[tokio::test]
async fn a_client_that_leaves_before_the_headers_gets_one_incomplete_record() {
    let gw = spawn().await;
    let before = gw.records().len();
    let sent = reqwest::Client::builder()
        .timeout(Duration::from_millis(300))
        .build()
        .unwrap()
        .post(gw.url("/v1/scripted/scripted"))
        .bearer_auth(token(&["analyst"]))
        .header(REQUEST_ID_HEADER, TRACE_ID)
        .json(&scripted_call(7, "slow-headers"))
        .send()
        .await;
    assert!(sent.is_err_and(|e| e.is_timeout()), "the client gave up");
    let record = wait_new(&gw, before).await;
    assert_eq!(record.outcome, Outcome::Incomplete);
    assert_eq!(record.status, NO_RESPONSE_STATUS);
    assert_eq!(record.reason.as_deref(), Some("no-response"));
    assert_eq!(record.mcp_check, None);
    assert_eq!(record.client_request_id.as_deref(), Some(TRACE_ID));
    // The app got the same ID the record holds.
    assert_eq!(gw.seen().last(), Some(&record.request_id));
    assert_eq!(record.services, ["scripted"]);
    assert_eq!(record.tools, ["lookup"]);
    // The app answers later: still exactly one record.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(gw.records().len(), before + 1, "{:#?}", gw.records());
}

// @lat: [[gateway#Request records#Requests that end without a response]]
#[tokio::test]
async fn a_client_that_leaves_mid_body_gets_one_unchecked_record() {
    let gw = spawn().await;
    let before = gw.records().len();
    let mut res = reqwest::Client::new()
        .post(gw.url("/v1/scripted/scripted"))
        .bearer_auth(token(&["analyst"]))
        .json(&scripted_call(7, "slow-body"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let id = only_id(res.headers());
    // The first half arrives at once: the body is passed on, not held.
    let first = tokio::time::timeout(Duration::from_secs(5), res.chunk())
        .await
        .expect("the first half is not held back")
        .unwrap()
        .unwrap();
    let whole = scripted_bytes(&scripted_call(7, "slow-body"));
    assert_eq!(&first[..], &whole[..whole.len() / 2]);
    // Not recorded yet: the outcome is not known.
    assert_eq!(gw.records().len(), before);
    drop(res);
    let record = wait_new(&gw, before).await;
    assert_eq!(record.request_id, id);
    assert_eq!(record.status, 200);
    assert_eq!(record.outcome, Outcome::Ok);
    assert_eq!(record.mcp_check, Some(McpCheck::Incomplete));
    assert_eq!(record.mcp_replies, None);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(gw.records().len(), before + 1);
}

// @lat: [[gateway#Request records#No secrets]]
#[tokio::test]
async fn read_mcp_replies_leave_no_arguments_or_results_in_records() {
    let log = captured_log();
    let gw = spawn().await;
    let analyst = token(&["analyst"]);
    let mut ids = Vec::new();
    for reply in ["ok", "tool-error", "rpc-error"] {
        let res = reqwest::Client::new()
            .post(gw.url("/v1/scripted/scripted?api_key=query-secret-333"))
            .bearer_auth(&analyst)
            .header("x-api-key", "header-secret-444")
            .json(&scripted_call(7, reply))
            .send()
            .await
            .unwrap();
        ids.push(only_id(res.headers()));
        let body = res.bytes().await.unwrap();
        assert!(!body.is_empty());
    }
    for id in &ids {
        for _ in 0..250 {
            if gw.records().iter().any(|r| &r.request_id == id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let records = serde_json::to_string(&gw.records()).unwrap();
    let lines = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    for secret in [
        analyst.as_str(),
        "argument-secret-111",
        "result-secret-222",
        "query-secret-333",
        "header-secret-444",
        "unknown tool",
    ] {
        assert!(!records.contains(secret), "record holds {secret}");
        assert!(!lines.contains(secret), "log holds {secret}");
    }
    for id in &ids {
        let ours: Vec<_> = lines
            .lines()
            .filter(|l| l.contains(id.as_str()) && l.contains(r#""target":"amoeba_request""#))
            .collect();
        assert_eq!(ours.len(), 1, "{id}: {ours:#?}");
        assert!(ours[0].contains(r#""mcp_check":"checked""#), "{}", ours[0]);
    }
}

/// The work ledger, on, for `gw`: a synthetic store in the test directory.
fn ledger_on(gw: &Gateway) -> Arc<amoeba::ledger::Ledger> {
    let l = amoeba::ledger::Ledger::open(amoeba::ledger::LedgerSettings {
        path: gw
            ._dir
            .path()
            .join("ledger.sqlite")
            .to_str()
            .unwrap()
            .to_string(),
        environment: "test-isolated".into(),
        data_class: "synthetic_test".into(),
        queue_capacity: 64,
        durable_wait_ms: 2000,
        idle_gap_ms: 1_800_000,
        allow_test_clock: false,
        allow_test_hooks: false,
        test_writer_delay_ms: 0,
    })
    .unwrap();
    assert!(gw.state.ledger.set(l.clone()).is_ok());
    l
}

// @lat: [[ledger#HTTP request records#Recorded at the gateway]]
#[tokio::test]
async fn direct_mcp_refused_and_incomplete_requests_are_stored_as_recorded() {
    let gw = spawn().await;
    let ledger = ledger_on(&gw);
    // A tool error read from a direct MCP reply.
    let (_, error_id, _, error) = scripted(&gw, &scripted_call(7, "tool-error")).await;
    assert_eq!(error.ledger, Some("queued"));
    // Refused before any token was checked.
    let before = gw.records().len();
    let res = reqwest::Client::new()
        .post(gw.url("/v1/scripted/scripted"))
        .json(&scripted_call(8, "ok"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let refused = wait_new(&gw, before).await;
    // The client leaves before the headers.
    let before = gw.records().len();
    let sent = reqwest::Client::builder()
        .timeout(Duration::from_millis(300))
        .build()
        .unwrap()
        .post(gw.url("/v1/scripted/scripted"))
        .bearer_auth(token(&["analyst"]))
        .json(&scripted_call(9, "slow-headers"))
        .send()
        .await;
    assert!(sent.is_err());
    let incomplete = wait_new(&gw, before).await;
    assert_eq!(incomplete.outcome, Outcome::Incomplete);
    // The app answers later: still one record, so one row.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let records = gw.records();
    assert_eq!(
        records
            .iter()
            .filter(|r| r.request_id == incomplete.request_id)
            .count(),
        1
    );
    ledger.shutdown();
    assert_eq!(
        ledger.admin_status()["http_requests"]["committed"],
        records.len()
    );

    let db = rusqlite::Connection::open_with_flags(
        gw._dir.path().join("ledger.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    type Row = (
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
        String,
    );
    let row = |id: &str| -> (i64, Row) {
        db.query_row(
            "SELECT count(*), status, outcome, reason, mcp_check, sub, mcp_tool_errors, client_request_id, route
             FROM http_requests WHERE request_id = ?1",
            [id],
            |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?))),
        )
        .unwrap()
    };
    let (n, e) = row(&error_id);
    assert_eq!(n, 1);
    assert_eq!(
        e,
        (
            200,
            "mcp_error".into(),
            Some("tool-error".into()),
            Some("checked".into()),
            Some("alice".into()),
            Some(1),
            Some(TRACE_ID.into()),
            "proxy".into()
        )
    );
    let (n, r) = row(&refused.request_id);
    assert_eq!(n, 1);
    assert_eq!(
        (r.0, r.1.as_str(), r.4.clone()),
        (401, "rejected", None),
        "no identity invented"
    );
    let (n, i) = row(&incomplete.request_id);
    assert_eq!(n, 1);
    assert_eq!(
        (i.0, i.1.as_str(), i.2.as_deref(), i.3.clone()),
        (
            i64::from(NO_RESPONSE_STATUS),
            "incomplete",
            Some("no-response"),
            None
        )
    );
    // Arguments and results stay out of the store.
    let mut bytes = Vec::new();
    for f in ["ledger.sqlite", "ledger.sqlite-wal", "ledger.sqlite-shm"] {
        bytes.extend(std::fs::read(gw._dir.path().join(f)).unwrap_or_default());
    }
    let text = String::from_utf8_lossy(&bytes);
    assert!(!text.contains("argument-secret-111") && !text.contains("result-secret-222"));
}

// @lat: [[ledger#HTTP request records#Recorded at the gateway]]
#[tokio::test]
async fn with_the_ledger_off_records_say_nothing_about_it() {
    let gw = spawn().await;
    let (_, _, _, record) = scripted(&gw, &scripted_call(7, "ok")).await;
    assert_eq!(record.ledger, None);
    assert!(gw.state.ledger.get().is_none());
}

// ---- when trust in a caller's request ID holds, and when it ends ----

/// A service token's claims as an admin issues them with
/// `request_id_authority`: every condition for trust holds.
fn trusted_service_claims() -> Claims {
    Claims {
        sub: "mcp:web".into(),
        roles: vec!["mcp:web".into()],
        exp: in_ten_minutes(),
        jti: "trusted".into(),
        kind: Some("service".into()),
        request_id_authority: true,
        ..Default::default()
    }
}

// @lat: [[gateway#Request records#Each trust condition is required]]
#[tokio::test]
async fn each_trust_condition_is_required() {
    // One case per condition of `Claims::may_set_request_id`: all hold
    // (T1), then each broken on its own (T2-T7).
    let cases: Vec<(&str, Claims, bool)> = vec![
        ("T1 every condition holds", trusted_service_claims(), true),
        (
            "T2 no request_id_authority",
            Claims {
                request_id_authority: false,
                ..trusted_service_claims()
            },
            false,
        ),
        (
            "T3 kind is not service",
            Claims {
                kind: Some("use".into()),
                ..trusted_service_claims()
            },
            false,
        ),
        (
            "T3 no kind",
            Claims {
                kind: None,
                ..trusted_service_claims()
            },
            false,
        ),
        (
            "T4 delegated (via)",
            Claims {
                via: Some("some-app".into()),
                ..trusted_service_claims()
            },
            false,
        ),
        (
            "T5 limited to services (svc)",
            Claims {
                svc: Some(vec!["web".into()]),
                ..trusted_service_claims()
            },
            false,
        ),
        (
            "T6 bound to a resource",
            Claims {
                resource: Some("https://gw.example.test/v1/web/".into()),
                ..trusted_service_claims()
            },
            false,
        ),
        (
            "T7 an OAuth client (client_id)",
            Claims {
                client_id: Some("https://client.example.test/meta.json".into()),
                ..trusted_service_claims()
            },
            false,
        ),
    ];
    for (what, claims, trusted) in &cases {
        assert_eq!(claims.may_set_request_id(), *trusted, "{what}");
    }

    // `resource` and `client_id` are not serialized: a signed token can never
    // carry them. Only the OAuth access-token check sets them, from its own
    // claims, so T6 and T7 are reachable there and not through a local token.
    let with_both = Claims {
        resource: Some("https://gw.example.test/v1/web/".into()),
        client_id: Some("https://client.example.test/meta.json".into()),
        ..trusted_service_claims()
    };
    let verified = local_engine(SECRET)
        .verify_token(&signed(SECRET, &with_both))
        .await
        .unwrap();
    assert_eq!(verified.resource, None);
    assert_eq!(verified.client_id, None);

    // The rest arrive in a signed token and are judged end to end: every
    // request succeeds, but only T1 sets the main ID, the one the app gets.
    let gw = spawn().await;
    for (what, claims, trusted) in cases
        .iter()
        .filter(|(what, ..)| !what.starts_with("T6") && !what.starts_with("T7"))
    {
        let before = gw.records().len();
        let seen_before = gw.seen().len();
        let res = gw
            .get(
                "/v1/web/echo",
                Some(&signed(SECRET, claims)),
                Some(TRACE_ID),
            )
            .await;
        assert_eq!(res.status(), StatusCode::OK, "{what}");
        let id = only_id(res.headers());
        let record = one_new(&gw, before);
        assert_eq!(record.request_id, id, "{what}");
        assert_eq!(record.status, 200, "{what}");
        assert_eq!(record.outcome, Outcome::Ok, "{what}");
        assert_eq!(
            &gw.seen()[seen_before..],
            std::slice::from_ref(&id),
            "{what}: the app gets the main ID, once"
        );
        if *trusted {
            assert_eq!(id, TRACE_ID, "{what}");
            assert_eq!(record.client_request_id, None, "{what}");
            assert_eq!(record.request_id_source, IdSource::TrustedService, "{what}");
        } else {
            assert!(is_uuid_v4(&id), "{what}: {id}");
            assert_eq!(
                record.client_request_id.as_deref(),
                Some(TRACE_ID),
                "{what}"
            );
            assert_eq!(record.request_id_source, IdSource::Amoeba, "{what}");
        }
    }
}

/// Asserts a refused request: 401, a fresh Amoeba UUID v4 unlike `not`,
/// the caller's ID kept as `client_request_id`, source `amoeba`, and exactly
/// one record for it, under the same ID. The app is never reached.
async fn assert_refused_with_amoeba_id(
    gw: &Gateway,
    bearer: &str,
    not: &[String],
    what: &str,
) -> String {
    let before = gw.records().len();
    let seen_before = gw.seen().len();
    let res = gw.get("/v1/web/echo", Some(bearer), Some(TRACE_ID)).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{what}");
    let id = only_id(res.headers());
    assert!(is_uuid_v4(&id), "{what}: {id}");
    assert_ne!(id, TRACE_ID, "{what}");
    assert!(!not.contains(&id), "{what}: {id} is not fresh");
    let record = one_new(gw, before);
    assert_eq!(record.request_id, id, "{what}");
    assert_eq!(
        record.client_request_id.as_deref(),
        Some(TRACE_ID),
        "{what}"
    );
    assert_eq!(record.request_id_source, IdSource::Amoeba, "{what}");
    assert_eq!(record.status, 401, "{what}");
    assert_eq!(record.outcome, Outcome::Rejected, "{what}");
    assert_eq!(gw.seen().len(), seen_before, "{what}: the app was reached");
    id
}

// @lat: [[gateway#Request records#Revoked and expired tokens lose trust]]
#[tokio::test]
async fn revoked_and_expired_trusted_tokens_are_refused_with_an_amoeba_id() {
    let engine = Arc::new(local_engine_with_revocation(SECRET, RevocationStore::new()));
    let gw = spawn_with(engine.clone()).await;
    let (trusted, claims) = engine
        .issue_service_token(
            "mcp:web",
            None,
            &["mcp:web".to_string()],
            Duration::from_secs(600),
            true,
        )
        .unwrap();

    // T8: trusted before revocation...
    let before = gw.records().len();
    let res = gw.get("/v1/web/echo", Some(&trusted), Some(TRACE_ID)).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(only_id(res.headers()), TRACE_ID);
    let record = one_new(&gw, before);
    assert_eq!(record.request_id, TRACE_ID);
    assert_eq!(record.request_id_source, IdSource::TrustedService);

    // ...and the same token refused once its jti is in the revocation store.
    engine
        .revocation_store
        .as_ref()
        .expect("the gateway's engine has a revocation store")
        .revoke(claims.jti.clone())
        .await;
    let first = assert_refused_with_amoeba_id(&gw, &trusted, &[], "T8 revoked").await;
    // Every refusal gets its own fresh ID.
    let second =
        assert_refused_with_amoeba_id(&gw, &trusted, std::slice::from_ref(&first), "T8 again")
            .await;

    // T9: a trusted token that expired an hour ago, past any clock leeway.
    let an_hour_ago = (amoeba::auth::issued::now_secs() - 3600) as usize;
    let expired = signed(
        SECRET,
        &Claims {
            exp: an_hour_ago,
            jti: "expired".into(),
            ..trusted_service_claims()
        },
    );
    assert_refused_with_amoeba_id(&gw, &expired, &[first, second], "T9 expired").await;
}
