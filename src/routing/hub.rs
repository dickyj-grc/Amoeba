//! The zero-idle tool hub: one MCP server at `/mcp/hub` in front of every
//! MCP app on the gateway.
//!
//! It offers two tools. `search_tools` searches the approved tool
//! definitions of all apps the caller may use ([`crate::apps::hub`]) and
//! starts nothing. `call_tool` calls one tool on one app, and only then is
//! that app woken. The call goes through [`proxy_handler`] like any request,
//! so roles, `tool:<name>` permissions, pinned tools, rate limits, credential
//! injection, the signed identity, task holding and the usage log all apply
//! exactly as if the client had called the app directly.
//!
//! An agent connects one server instead of dozens, and idle apps cost
//! nothing even while they are discoverable.

use crate::apps::hub::{self, DEFAULT_LIMIT, MAX_LIMIT};
use crate::auth::Claims;
use crate::auth::middleware::verify_request_token;
use crate::routing::confirm;
use crate::routing::mcp_protocol::{
    self, Cache, MODERN, RpcError, Server, StateBinding, negotiate,
};
use crate::routing::proxy::{APP_RESTARTING, COLD_START_PENDING, proxy_handler};
use crate::routing::ratelimit;
use crate::routing::resource_metadata::WELL_KNOWN_PREFIX;
use crate::routing::skills_mcp;
use crate::state::AppState;
use axum::{
    Json,
    body::Body,
    extract::{ConnectInfo, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::info;

pub const HUB_PATH: &str = "/mcp/hub";
/// The hub's identity and the MCP revisions it speaks, newest first:
/// 2026-07-28 per request, the rest through `initialize`.
pub const SERVER: Server = Server {
    name: "amoeba-hub",
    title: Some("Amoeba tool hub"),
    versions: &[MODERN, "2025-11-25", "2025-06-18", "2025-03-26"],
};
const INSTRUCTIONS: &str = "Use search_tools to find a tool across all apps on this gateway, then call_tool to run it. Searching never starts an app.";
/// The hub's two tools and its discovery are the same for every caller and
/// change only with a new gateway version, so any cache may keep them.
const STATIC_CACHE: Cache = Cache {
    ttl: std::time::Duration::from_secs(60 * 60),
    public: true,
};
/// Discovery is the same for every caller but changes when a skill library
/// is installed or removed (the Skills extension), so it is kept briefly.
const DISCOVER_CACHE: Cache = Cache {
    ttl: std::time::Duration::from_secs(5 * 60),
    public: true,
};
const MAX_BODY: usize = 10 * 1024 * 1024;

/// Set by the hub on the requests it sends through the proxy: the caller,
/// already verified. Request extensions cannot come from the network, so a
/// client cannot forge this.
#[derive(Clone, Debug)]
pub struct HubCall(pub Claims);

fn hub_resource(state: &AppState, headers: &HeaderMap) -> String {
    format!("{}{HUB_PATH}", state.public_origin(headers))
}

fn unauthorized(state: &AppState, headers: &HeaderMap, error: Option<&str>) -> Response {
    let origin = state.public_origin(headers);
    let mut challenge =
        format!("Bearer resource_metadata=\"{origin}{WELL_KNOWN_PREFIX}{HUB_PATH}\"");
    if let Some(e) = error {
        challenge.push_str(&format!(", error=\"{e}\""));
    }
    let mut response = StatusCode::UNAUTHORIZED.into_response();
    if let Ok(value) = HeaderValue::from_str(&challenge) {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, value);
    }
    response
}

/// `GET /.well-known/oauth-protected-resource/mcp/hub` (RFC 9728).
pub async fn metadata(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let mut body = json!({
        "resource": hub_resource(&state, &headers),
        "bearer_methods_supported": ["header"],
        "resource_name": "Amoeba tool hub",
    });
    let servers = state
        .authorization_servers
        .get()
        .cloned()
        .unwrap_or_default();
    if !servers.is_empty() {
        body["authorization_servers"] = json!(servers);
    }
    if state.oauth.get().is_some() {
        body["scopes_supported"] = json!([crate::oauth::SCOPE]);
    }
    Json(body).into_response()
}

/// `GET /mcp/hub`: the hub answers each request on its own POST and never
/// opens a server-to-client stream.
pub async fn get_not_allowed() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response()
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Response {
    Json(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
        .into_response()
}

/// JSON-RPC error for "the app is still starting, send the same request
/// again". JSON-RPC 2.0 leaves -32000..-32099 to the server; -32001 is the
/// code MCP SDKs already use for a request that timed out, which is what a
/// client would see if we kept waiting past its deadline, and a timeout is
/// safe to retry. `data` says so explicitly for clients that look.
pub const RETRY_LATER_CODE: i64 = -32001;

/// Proxy rejection reasons that mean the app is starting, not broken.
const RETRYABLE_REASONS: &[&str] = &[COLD_START_PENDING, "app-not-ready", APP_RESTARTING];

/// Why a call through the proxy failed.
#[derive(Debug, PartialEq)]
enum CallError {
    /// The app is starting; the same call works after `retry_after` seconds.
    Starting {
        message: String,
        retry_after: u64,
    },
    Failed(String),
}

impl From<String> for CallError {
    fn from(message: String) -> Self {
        CallError::Failed(message)
    }
}

fn retry_later(message: &str, retry_after: u64) -> RpcError {
    let mut error = RpcError::new(RETRY_LATER_CODE, message);
    error.data = Some(
        json!({"retryable": true, "retryAfterSeconds": retry_after, "reason": COLD_START_PENDING}),
    );
    error
}

fn tool_text(text: impl Into<String>, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text.into()}], "isError": is_error})
}

fn hub_tools() -> Value {
    json!([
        {
            "name": "search_tools",
            "title": "Search tools",
            "description": "Search the tools of every app on this Amoeba gateway that you may use. Starts nothing, so it is free and fast. Returns each match's service, tool name, description and input schema; call one with call_tool.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "What you want to do, e.g. 'find unpaid invoices' or 'open a web page'. Empty lists everything."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT}
                }
            },
            "annotations": {"readOnlyHint": true, "openWorldHint": false}
        },
        {
            "name": "call_tool",
            "title": "Call a tool",
            "description": "Call one tool found with search_tools. The app is started if it is asleep, which can take a few seconds the first time. Your roles decide what you may call.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "service": {"type": "string", "description": "The service from search_tools."},
                    "tool": {"type": "string", "description": "The tool name from search_tools."},
                    "arguments": {"type": "object", "description": "Arguments matching the tool's input schema."}
                },
                "required": ["service", "tool"]
            }
        }
    ])
}

/// `POST /mcp/hub`: a stateless MCP server over Streamable HTTP (JSON
/// responses only).
pub async fn handle(
    State(state): State<Arc<AppState>>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let public_origin = state.oauth.get().map(|o| o.issuer());
    if let Some(forbidden) = crate::routing::mcp_origin::reject_untrusted(&headers, public_origin) {
        return forbidden;
    }
    let claims = match verify_request_token(&state.jwt_engine, &headers).await {
        Ok(claims) => claims,
        Err(_) => return unauthorized(&state, &headers, None),
    };
    crate::metering::request_log::note_caller(&claims);
    // An OAuth token works here only when it was issued for the hub.
    if let Some(aud) = &claims.resource
        && *aud != hub_resource(&state, &headers)
    {
        return unauthorized(&state, &headers, Some("invalid_token"));
    }
    if let Err(retry) = state.limits.allow_request(
        &format!("hub|user:{}", claims.sub),
        ratelimit::default_per_minute(),
    ) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, retry.to_string())],
        )
            .into_response();
    }

    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        return rpc_error(&Value::Null, -32700, "parse error");
    };
    if message.is_array() {
        return rpc_error(&Value::Null, -32600, "batches are not supported");
    }
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    crate::metering::request_log::note_mcp_method(method);
    let Some(id) = message.get("id").cloned() else {
        // A notification, such as notifications/initialized.
        return StatusCode::ACCEPTED.into_response();
    };
    let ctx = match negotiate(&SERVER, &headers, &message) {
        Ok(ctx) => ctx,
        Err(error) => return error.into_response(&id),
    };
    let params = message.get("params").cloned().unwrap_or(json!({}));
    // What the work ledger said about this call, if on.
    let mut ledger_ack: Option<crate::ledger::Ack> = None;

    let result = match method {
        "server/discover" => Ok(ctx.complete(
            &SERVER,
            SERVER.discover(
                capabilities(&state),
                skills_mcp::instructions(&state, Some(INSTRUCTIONS)).as_deref(),
            ),
            Some(DISCOVER_CACHE),
        )),
        // Handshake methods exist only before 2026-07-28.
        "initialize" if !ctx.is_modern() => Ok(json!({
            "protocolVersion": SERVER.initialize_version(
                params.get("protocolVersion").and_then(Value::as_str)
            ),
            "capabilities": capabilities(&state),
            "serverInfo": SERVER.info(),
            "instructions": skills_mcp::instructions(&state, Some(INSTRUCTIONS))
        })),
        "ping" if !ctx.is_modern() => Ok(json!({})),
        "tools/list" => Ok(ctx.complete(
            &SERVER,
            json!({"tools": hub_tools_for(&state)}),
            Some(STATIC_CACHE),
        )),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            // Numbered before anything else happens to the call, so a call that
            // never reaches the ledger leaves a hole in `ingress_seq`.
            let ingress = state.ledger.get().map(|l| l.ingress());
            // Only a risky call_tool asks for input (routing::confirm);
            // state the hub did not seal for this caller and call is refused.
            let binding = StateBinding::new(
                &json!([claims.org_id, claims.sub, claims.via]).to_string(),
                method,
                &json!([params.get("name"), params.get("arguments")]),
            );
            match mcp_protocol::verified_retry(&state.mcp_state, &binding, &params) {
                Err(error) => {
                    ledger_ack =
                        note_in_ledger(&state, ingress, &claims, name, &args, None, Err(&error))
                            .await;
                    Err(error)
                }
                Ok((retry, sealed)) => {
                    let attempt = confirm::Attempt {
                        ctx: &ctx,
                        binding: &binding,
                        retry: &retry,
                        sealed: sealed.as_ref(),
                    };
                    let mut answered = None;
                    let outcome = match name {
                        "search_tools" => Ok(search_tools(&state, &claims, &args)),
                        // Scoped so the ledger knows whether the app itself answered.
                        "call_tool" => {
                            let (out, seen) = crate::ledger::upstream::observe(call_tool(
                                &state, &claims, peer, &args, &attempt,
                            ))
                            .await;
                            answered = seen;
                            out
                        }
                        _ => Err(RpcError::new(-32602, format!("unknown tool '{name}'"))),
                    };
                    ledger_ack = note_in_ledger(
                        &state,
                        ingress,
                        &claims,
                        name,
                        &args,
                        answered,
                        outcome.as_ref(),
                    )
                    .await;
                    // The agent sees which request ran its call (request_log).
                    outcome.map(|mut result| {
                        crate::metering::request_log::add_ids_to_result(&mut result);
                        if let Some(ack) = &ledger_ack {
                            ack.add_to_result(&mut result);
                        }
                        ctx.complete(&SERVER, result, None)
                    })
                }
            }
        }
        // The MCP Skills extension, when a skill library is installed.
        other => skills_mcp::handle(&state, &ctx, &SERVER, &claims, other, &params)
            .await
            .unwrap_or_else(|| Err(RpcError::method_not_found(&ctx, method))),
    };
    let mut response = match result {
        Ok(value) => mcp_protocol::result_response(&id, value),
        Err(error) => error.into_response(&id),
    };
    if let Some(ack) = ledger_ack {
        response.headers_mut().insert(
            header::HeaderName::from_static("x-amoeba-ledger"),
            header::HeaderValue::from_static(ack.header_value()),
        );
    }
    response
}

/// Records one hub `tools/call` in the work ledger and waits briefly for
/// its commit. Only names and the outcome are kept: never the arguments, the
/// result, the query or the token.
async fn note_in_ledger(
    state: &AppState,
    ingress: Option<u64>,
    claims: &Claims,
    name: &str,
    args: &Value,
    answered: Option<&'static str>,
    outcome: Result<&Value, &RpcError>,
) -> Option<crate::ledger::Ack> {
    let ledger = state.ledger.get()?;
    // `ok` and `tool_error` only when the app itself answered the tools/call;
    // a result the gateway made up (unknown service, app down, refused) is
    // , never a witnessed call.
    let (kind, reason) = match outcome {
        Err(e) => ("rpc_error", Some(e.code.to_string())),
        Ok(_) if name == "search_tools" => ("ok", Some("hub_local".to_string())),
        Ok(_) if answered == Some("rpc_error") => ("upstream_rpc_error", None),
        Ok(v) if answered == Some("result") => {
            if v.get("isError") == Some(&Value::Bool(true)) {
                ("tool_error", None)
            } else {
                ("ok", None)
            }
        }
        Ok(_) => ("gateway_refused", None),
    };
    let event = crate::ledger::call_event(ingress?, claims, name, args, kind, reason);
    Some(ledger.record(event).await)
}

/// The hub's tools; with the ledger on, `call_tool` also takes `work_id`.
fn hub_tools_for(state: &AppState) -> Value {
    let mut tools = hub_tools();
    if state.ledger.get().is_some()
        && let Some(call) = tools
            .as_array_mut()
            .and_then(|t| t.iter_mut().find(|t| t["name"] == "call_tool"))
        && let Some(props) = call["inputSchema"]["properties"].as_object_mut()
    {
        props.insert(
            "work_id".into(),
            json!({"type": "string", "description": "Optional. The Work ID (amoeba/work_id) to record this call under, or \"new\" to open one. Never sent to the app."}),
        );
    }
    tools
}

fn capabilities(state: &AppState) -> Value {
    let mut capabilities = json!({"tools": {"listChanged": false}});
    skills_mcp::add_capabilities(state, &mut capabilities);
    capabilities
}

fn search_tools(state: &AppState, claims: &Claims, args: &Value) -> Value {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_LIMIT, |l| l as usize);
    let awake: HashMap<String, bool> = state
        .runtime_states
        .load()
        .iter()
        .map(|(name, rt)| (name.clone(), rt.is_running() == Some(true)))
        .collect();
    let hits = hub::search(
        &state.tool_index.snapshot(),
        &state.catalog.load(),
        claims,
        &awake,
        query,
        limit,
    );
    let summary = if hits.is_empty() {
        "No tools you may use match that.".to_string()
    } else {
        hits.iter()
            .map(|h| format!("{} / {}: {}", h.service, h.tool, h.description))
            .collect::<Vec<_>>()
            .join("\n")
    };
    json!({
        "content": [{"type": "text", "text": summary}],
        "structuredContent": {"tools": hits},
        "isError": false
    })
}

/// One JSON-RPC exchange with an app through the proxy. Returns the reply
/// for `rpc_id` and the session id the app gave, if any.
async fn exchange(
    state: &Arc<AppState>,
    claims: &Claims,
    peer: Option<ConnectInfo<SocketAddr>>,
    service: &str,
    subpath: &str,
    session: Option<&str>,
    message: Value,
) -> Result<(Option<Value>, Option<String>), CallError> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(format!("/v1/{service}/{subpath}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream");
    if let Some(session) = session {
        builder = builder.header("mcp-session-id", session);
    }
    let mut req = builder
        .body(Body::from(message.to_string()))
        .map_err(|e| e.to_string())?;
    req.extensions_mut().insert(HubCall(claims.clone()));
    confirm::attach(&mut req);
    // Boxed: held inline, the proxy's large future enlarged every hub future
    // and poll frame above it and overflowed a 2 MiB thread stack.
    let response = Box::pin(proxy_handler(
        State(state.clone()),
        Path((service.to_string(), subpath.to_string())),
        peer,
        req,
    ))
    .await
    .unwrap_or_else(|status| status.into_response());

    let status = response.status();
    let retry_after = response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let session = response
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let reason = response
        .headers()
        .get("x-amoeba-rejection-reason")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let sse = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.starts_with("text/event-stream"));
    let bytes = axum::body::to_bytes(response.into_body(), MAX_BODY)
        .await
        .map_err(|e| format!("reading the reply from '{service}' failed: {e}"))?;
    if !status.is_success() {
        let detail = String::from_utf8_lossy(&bytes).trim().to_string();
        if let (Some(r), Some(retry_after)) = (&reason, retry_after)
            && RETRYABLE_REASONS.contains(&r.as_str())
        {
            let message = if detail.is_empty() {
                format!("'{service}' is starting; call again in {retry_after}s")
            } else {
                format!("{detail} (call again in {retry_after}s)")
            };
            return Err(CallError::Starting {
                message,
                retry_after,
            });
        }
        return Err(CallError::Failed(match (reason, detail.is_empty()) {
            (Some(r), true) => format!("'{service}' refused the call ({status}, {r})"),
            (Some(r), false) => format!("'{service}' refused the call ({status}, {r}): {detail}"),
            (None, _) => format!("'{service}' answered {status}"),
        }));
    }
    let Some(rpc_id) = message.get("id").cloned() else {
        return Ok((None, session));
    };
    let text = String::from_utf8_lossy(&bytes);
    let messages: Vec<Value> = if sse {
        text.lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .filter_map(|d| serde_json::from_str(d.trim()).ok())
            .collect()
    } else {
        serde_json::from_str(&text).into_iter().collect()
    };
    let reply = messages
        .into_iter()
        .find(|m| m.get("id") == Some(&rpc_id))
        .ok_or_else(|| CallError::Failed(format!("'{service}' sent no answer")))?;
    Ok((Some(reply), session))
}

/// A catalog tool call's future, boxed here in a plain function so that its
/// size is not reserved in `call_tool`'s poll frame on every hub call.
fn catalog_call<'a>(
    state: &'a Arc<AppState>,
    claims: &'a Claims,
    service: &'a str,
    config: &'a crate::config::schema::ServiceConfig,
    tool: &'a str,
    arguments: &'a Value,
    attempt: &'a confirm::Attempt<'_>,
) -> std::pin::Pin<Box<impl Future<Output = Result<Value, RpcError>> + 'a>> {
    Box::pin(super::catalog_mcp::call(
        state, claims, service, config, tool, arguments, attempt,
    ))
}

/// `call_tool`: a risky call is first put to the user
/// ([`confirm::gate`]) before anything reaches its app. An app still
/// starting is a retryable JSON-RPC error.
async fn call_tool(
    state: &Arc<AppState>,
    claims: &Claims,
    peer: Option<ConnectInfo<SocketAddr>>,
    args: &Value,
    attempt: &confirm::Attempt<'_>,
) -> Result<Value, RpcError> {
    let service = args
        .get("service")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let tool = args.get("tool").and_then(Value::as_str).unwrap_or_default();
    let arguments = args.get("arguments").cloned().unwrap_or(json!({}));
    if service.is_empty() || tool.is_empty() {
        return Ok(tool_text("call_tool needs 'service' and 'tool'.", true));
    }
    let Some(config) = state.catalog.load().services.get(service).cloned() else {
        return Ok(tool_text(format!("There is no service '{service}'."), true));
    };
    if super::catalog_mcp::uses_catalog(&config) {
        return catalog_call(state, claims, service, &config, tool, &arguments, attempt).await;
    }
    let subpath = hub::mcp_subpath(&config);
    // No one is asked to confirm a call they may not make: the proxy
    // refuses that one as before.
    if hub::may_call(service, &config, claims, tool) {
        let call = confirm::Call {
            service,
            config: &config,
            subpath: &subpath,
            tool: Some(tool),
            arguments: &arguments,
        };
        match confirm::gate(state, claims, attempt, &call).await? {
            confirm::Gate::Answer(answer) => return Ok(answer),
            confirm::Gate::Proceed(confirmed) => {
                return confirm::run_confirmed(
                    confirmed,
                    run_tool(state, claims, peer, service, tool, &subpath, arguments),
                )
                .await;
            }
        }
    }
    run_tool(state, claims, peer, service, tool, &subpath, arguments).await
}

/// initialize, initialized and tools/call on the app, through the proxy.
async fn run_tool(
    state: &Arc<AppState>,
    claims: &Claims,
    peer: Option<ConnectInfo<SocketAddr>>,
    service: &str,
    tool: &str,
    subpath: &str,
    arguments: Value,
) -> Result<Value, RpcError> {
    run_tool_inner(state, claims, peer, service, tool, subpath, arguments)
        .await
        .map(mcp_protocol::upstream_result)
        .map_err(|(message, retry_after)| retry_later(&message, retry_after))
}

async fn run_tool_inner(
    state: &Arc<AppState>,
    claims: &Claims,
    peer: Option<ConnectInfo<SocketAddr>>,
    service: &str,
    tool: &str,
    subpath: &str,
    arguments: Value,
) -> Result<Value, (String, u64)> {
    info!(user = %claims.sub, service, tool, "🔎 hub call_tool");

    // initialize → initialized → tools/call, as a client would; the first
    // request wakes the app if it is asleep.
    let init = json!({"jsonrpc": "2.0", "id": "hub-init", "method": "initialize", "params": {
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": {"name": "amoeba-hub", "version": env!("CARGO_PKG_VERSION")}
    }});
    let session = match exchange(state, claims, peer, service, subpath, None, init).await {
        Ok((_, session)) => session,
        Err(e) => return failed(e),
    };
    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let _ = exchange(
        state,
        claims,
        peer,
        service,
        subpath,
        session.as_deref(),
        initialized,
    )
    .await;

    let call = json!({"jsonrpc": "2.0", "id": "hub-call", "method": "tools/call",
        "params": {"name": tool, "arguments": arguments}});
    match exchange(
        state,
        claims,
        peer,
        service,
        subpath,
        session.as_deref(),
        call,
    )
    .await
    {
        Ok((Some(reply), _)) => Ok(if let Some(result) = reply.get("result") {
            crate::ledger::upstream::mark("result");
            result.clone()
        } else {
            let message = reply
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("the tool call failed");
            crate::ledger::upstream::mark("rpc_error");
            tool_text(format!("{service} / {tool}: {message}"), true)
        }),
        Ok((None, _)) => Ok(tool_text(format!("'{service}' sent no answer"), true)),
        Err(e) => failed(e),
    }
}

/// A failed call: an app still starting becomes a retryable JSON-RPC error
/// (`Err`); anything else is a tool result with `isError`, as before.
fn failed(error: CallError) -> Result<Value, (String, u64)> {
    match error {
        CallError::Starting {
            message,
            retry_after,
        } => Err((message, retry_after)),
        CallError::Failed(message) => Ok(tool_text(message, true)),
    }
}
