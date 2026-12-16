//! One record per external request, refusals included, and the
//! `x-request-id` every response carries.
//!
//! [`request_record`] wraps the whole router. It assigns the request ID
//! ([`assign_request_ids`]): Amoeba's own UUID v4, with a caller's
//! `x-request-id` kept apart as `client_request_id`; only a trusted service
//! token sets the main ID. It runs the request with a [`RequestContext`] in
//! a task-local, sets the ID on the response, adds it to `/mcp` and hub
//! JSON-RPC errors (and the hub's tool results), and writes one [`Record`].
//! Handlers add what they learn to the context:
//! [`crate::routing::proxy::proxy_handler`] the service, tools, wake and
//! upstream times, and the auth checks the caller. `/mcp` and `/mcp/hub`
//! call the proxy in-process, in the same task, so their inner calls fill
//! the same record and send the same ID upstream instead of making records
//! of their own.
//!
//! The record has no field for headers, bodies, query strings, tool
//! arguments or tokens, so none of them can reach it or the log line.

// @lat: [[gateway#Request records]]

use crate::auth::{Claims, JwtEngine};
use crate::state::AppState;
use axum::{
    body::{Body, Bytes, HttpBody},
    extract::{Request, State},
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE},
    },
    middleware::Next,
    response::Response,
};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// The correlation header, read from the caller and set on every response.
pub const REQUEST_ID_HEADER: &str = "x-request-id";
/// Keys of the IDs in a JSON-RPC error's `data`.
pub const DATA_REQUEST_ID: &str = "request_id";
pub const DATA_CLIENT_REQUEST_ID: &str = "client_request_id";
/// Keys of the IDs in a hub tool result's `_meta` (MCP's place for extra
/// result data; the tool's own content is left as it is).
pub const META_REQUEST_ID: &str = "amoeba/request_id";
pub const META_CLIENT_REQUEST_ID: &str = "amoeba/client_request_id";
/// Longest caller-supplied ID kept; longer ones are dropped.
pub const MAX_REQUEST_ID_LEN: usize = 128;
/// Records kept in memory; the oldest go first.
pub const DEFAULT_CAPACITY: usize = 1000;
/// Services and tools kept per record (an `/mcp` `tools/list` can reach many).
const MAX_NAMES: usize = 8;
/// Longest tool name kept; names come from the caller's request body.
const MAX_NAME_LEN: usize = 128;
/// Largest gateway-built JSON-RPC reply read to tell an MCP error.
const MAX_INSPECT_BYTES: u64 = 1024 * 1024;
/// Set by the proxy on its refusals ([`crate::routing::proxy`]).
const REJECTION_REASON_HEADER: &str = "x-amoeba-rejection-reason";

/// Whether a caller-supplied request ID is kept: 1 to 128 characters of
/// letters, digits and `.`, `_`, `:`, `-`. That fits UUIDs, ULIDs and trace
/// IDs, and nothing that could break a header or a log line.
pub fn is_valid_request_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_REQUEST_ID_LEN
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// The caller's `x-request-id` when there is exactly one and it is valid.
fn incoming_request_id(headers: &HeaderMap) -> Option<String> {
    let mut values = headers.get_all(REQUEST_ID_HEADER).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return None;
    };
    value
        .to_str()
        .ok()
        .filter(|v| is_valid_request_id(v))
        .map(str::to_string)
}

/// A new Amoeba request ID: a UUID v4.
pub fn new_request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Who set the main request ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IdSource {
    /// Amoeba generated it: every request but a trusted service's.
    Amoeba,
    /// A trusted service token sent it ([`Claims::may_set_request_id`]).
    TrustedService,
}

/// The IDs of one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestIds {
    /// The main ID: on the response, upstream, in records and approvals.
    pub request_id: String,
    /// What an ordinary caller sent as `x-request-id`, when valid. Kept for
    /// correlation; it never replaces `request_id`.
    pub client_request_id: Option<String>,
    pub source: IdSource,
}

/// Assigns the request's IDs. Amoeba always makes its own; a caller's valid
/// `x-request-id` is kept as `client_request_id`. Only when the same request
/// carries a bearer token that verifies (signature, expiry, revocation) and
/// [`Claims::may_set_request_id`] does the caller's ID become the main one.
/// Nothing else (a header, a token's label, an unverified identity) makes a
/// caller trusted. A missing, invalid or repeated header counts as none.
pub async fn assign_request_ids(jwt: &JwtEngine, headers: &HeaderMap) -> RequestIds {
    let Some(sent) = incoming_request_id(headers) else {
        return RequestIds {
            request_id: new_request_id(),
            client_request_id: None,
            source: IdSource::Amoeba,
        };
    };
    if sent_by_trusted_service(jwt, headers).await {
        return RequestIds {
            request_id: sent,
            client_request_id: None,
            source: IdSource::TrustedService,
        };
    }
    RequestIds {
        request_id: new_request_id(),
        client_request_id: Some(sent),
        source: IdSource::Amoeba,
    }
}

/// Whether the request's bearer token verifies and may set the main ID. A
/// token that fails is not logged here: the route's own check reports it.
async fn sent_by_trusted_service(jwt: &JwtEngine, headers: &HeaderMap) -> bool {
    let Some(token) = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return false;
    };
    jwt.verify_token(token)
        .await
        .is_ok_and(|claims| claims.may_set_request_id())
}

/// What the gateway did with the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Answered with success: by the app, or by the gateway itself.
    Ok,
    /// Refused by the gateway (auth, access, rate limit, capacity, a start
    /// that failed or is still running, ...); `reason` says which.
    Rejected,
    /// Forwarded, and the app answered with an HTTP error.
    AppError,
    /// HTTP success, but the `/mcp` or `/mcp/hub` reply is a JSON-RPC error
    /// or a tool result marked `isError`.
    McpError,
    /// The gateway failed without a rejection reason (such as a 502).
    Error,
}

/// One external request. Written when the response headers are ready, so a
/// streamed body (SSE) is not waited for: its bytes and length are not in
/// the record.
#[derive(Debug, Clone, Serialize)]
pub struct Record {
    pub request_id: String,
    /// The caller's own `x-request-id`, when it sent a valid one and is not
    /// a trusted service.
    pub client_request_id: Option<String>,
    pub request_id_source: IdSource,
    /// Unix milliseconds when the request arrived.
    pub at_ms: u64,
    pub method: String,
    /// `proxy`, `mcp`, `hub`, `admin`, `auth`, `oauth` or `discovery`.
    pub route: &'static str,
    /// The verified caller (`alice`, or `alice via app`); none when anonymous
    /// or refused before a token was checked.
    pub caller: Option<String>,
    pub org: Option<String>,
    /// Services the request reached through the proxy, in order.
    pub services: Vec<String>,
    pub operation: Option<String>,
    /// MCP tool names called (never their arguments).
    pub tools: Vec<String>,
    pub status: u16,
    pub outcome: Outcome,
    /// The rejection reason (`role`, `rate-limit`, `driver-start-failed`,
    /// ...), or what kind of MCP error.
    pub reason: Option<String>,
    /// Time spent starting or waiting for a sleeping app; none when warm.
    pub wake_ms: Option<u64>,
    /// Time from sending to the app until its response headers; none when
    /// nothing was forwarded.
    pub upstream_ms: Option<u64>,
    /// Time until the response headers.
    pub total_ms: u64,
    /// Proxy calls made for this request (several for `/mcp` and the hub).
    pub calls: u32,
}

/// The outcome of one proxy call.
#[derive(Debug, Clone)]
struct CallResult {
    status: u16,
    forwarded: bool,
    reason: Option<String>,
}

#[derive(Debug, Default)]
struct Facts {
    caller: Option<String>,
    org: Option<String>,
    services: Vec<String>,
    operation: Option<String>,
    tools: Vec<String>,
    wake_ms: Option<u64>,
    upstream_ms: Option<u64>,
    calls: u32,
    /// Whether the proxy call now running reached the app.
    forwarded: bool,
    last_call: Option<CallResult>,
}

/// The request being handled: its ID and what handlers learned about it.
#[derive(Clone)]
pub struct RequestContext {
    id: Arc<str>,
    client_id: Option<Arc<str>>,
    source: IdSource,
    facts: Arc<Mutex<Facts>>,
}

tokio::task_local! {
    static CURRENT: RequestContext;
}

impl RequestContext {
    fn new(ids: &RequestIds) -> Self {
        RequestContext {
            id: Arc::from(ids.request_id.as_str()),
            client_id: ids.client_request_id.as_deref().map(Arc::from),
            source: ids.source,
            facts: Arc::default(),
        }
    }

    fn facts(&self) -> MutexGuard<'_, Facts> {
        self.facts.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn with_facts(f: impl FnOnce(&mut Facts)) {
    let _ = CURRENT.try_with(|ctx| f(&mut ctx.facts()));
}

/// The current request's ID, inside [`request_record`].
pub fn current_request_id() -> Option<String> {
    CURRENT.try_with(|ctx| ctx.id.to_string()).ok()
}

/// Who chose the current request's ID, for the ledger's request-ID
/// provenance (`request_id_source`): `amoeba` or `trusted_service`.
pub fn current_request_id_source() -> Option<&'static str> {
    CURRENT
        .try_with(|ctx| match ctx.source {
            IdSource::Amoeba => "amoeba",
            IdSource::TrustedService => "trusted_service",
        })
        .ok()
}

/// The current request's `client_request_id`, if the caller sent one.
pub fn current_client_request_id() -> Option<String> {
    CURRENT
        .try_with(|ctx| ctx.client_id.as_deref().map(str::to_string))
        .ok()
        .flatten()
}

/// Adds the current request's IDs to a hub tool result's `_meta`, so the
/// agent sees which request ran its call. A result that is not an object,
/// or whose `_meta` is not one, is left as it is.
pub fn add_ids_to_result(result: &mut Value) {
    let Ok((id, client)) = CURRENT.try_with(|ctx| (ctx.id.clone(), ctx.client_id.clone())) else {
        return;
    };
    let Some(meta) = result
        .as_object_mut()
        .map(|r| {
            r.entry("_meta")
                .or_insert_with(|| Value::Object(Map::new()))
        })
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    meta.insert(META_REQUEST_ID.into(), Value::from(&*id));
    if let Some(client) = client {
        meta.insert(META_CLIENT_REQUEST_ID.into(), Value::from(&*client));
    }
}

/// Records the verified caller.
pub fn note_caller(claims: &Claims) {
    let caller = match &claims.via {
        Some(via) => format!("{} via {via}", claims.sub),
        None => claims.sub.clone(),
    };
    let org = claims.org_id.clone();
    with_facts(|f| {
        f.caller = Some(caller);
        f.org = org;
    });
}

fn push_name(list: &mut Vec<String>, name: &str) {
    if list.len() < MAX_NAMES && !list.iter().any(|n| n == name) {
        list.push(name.chars().take(MAX_NAME_LEN).collect());
    }
}

/// Records a service found in the catalog.
pub fn note_service(service: &str) {
    with_facts(|f| push_name(&mut f.services, service));
}

/// Records the operation a call resolved to (`read`, `add`, a rule, ...).
pub fn note_operation(operation: &str) {
    let operation = operation.to_string();
    with_facts(|f| f.operation = Some(operation));
}

/// Records the MCP tools a call names.
pub fn note_tools(tools: &[String]) {
    with_facts(|f| {
        for tool in tools {
            push_name(&mut f.tools, tool);
        }
    });
}

fn millis(since: Instant) -> u64 {
    since.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

/// Adds time spent waking an app.
pub fn note_wake(since: Instant) {
    let ms = millis(since);
    with_facts(|f| f.wake_ms = Some(f.wake_ms.unwrap_or(0).saturating_add(ms)));
}

/// Adds time spent waiting for an app's response headers.
pub fn note_upstream(since: Instant) {
    let ms = millis(since);
    with_facts(|f| f.upstream_ms = Some(f.upstream_ms.unwrap_or(0).saturating_add(ms)));
}

/// Marks the proxy call now running as answered by the app, so its status
/// and headers (a `x-amoeba-rejection-reason` included) are the app's.
pub fn note_forwarded() {
    with_facts(|f| f.forwarded = true);
}

/// Starts one proxy call.
pub fn begin_call() {
    with_facts(|f| {
        f.calls += 1;
        f.forwarded = false;
    });
}

/// Ends one proxy call with what it returned.
pub fn end_call(result: &Result<Response, StatusCode>) {
    let (status, reason) = match result {
        Ok(response) => (response.status(), rejection_reason(response.headers())),
        Err(status) => (*status, None),
    };
    with_facts(|f| {
        f.last_call = Some(CallResult {
            status: status.as_u16(),
            forwarded: f.forwarded,
            reason,
        });
    });
}

fn rejection_reason(headers: &HeaderMap) -> Option<String> {
    headers
        .get(REJECTION_REASON_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// A reason for a refusal that carries no rejection header.
fn status_reason(status: StatusCode) -> Option<String> {
    if !status.is_client_error() && !status.is_server_error() {
        return None;
    }
    Some(
        match status {
            StatusCode::BAD_REQUEST => "bad-request",
            StatusCode::UNAUTHORIZED => "unauthorized",
            StatusCode::FORBIDDEN => "forbidden",
            StatusCode::NOT_FOUND => "not-found",
            StatusCode::METHOD_NOT_ALLOWED => "method-not-allowed",
            StatusCode::PAYLOAD_TOO_LARGE => "payload-too-large",
            StatusCode::TOO_MANY_REQUESTS => "rate-limit",
            StatusCode::BAD_GATEWAY => "bad-gateway",
            _ => return Some(format!("status-{}", status.as_u16())),
        }
        .to_string(),
    )
}

/// Which part of the API a path belongs to; `None` for health probes and
/// the web console, which get the header but no record (a probe every few
/// seconds and a page's assets would push requests out of the log).
pub fn route_kind(path: &str) -> Option<&'static str> {
    if path.starts_with("/v1/") {
        Some("proxy")
    } else if path == crate::routing::hub::HUB_PATH {
        Some("hub")
    } else if path == "/mcp" {
        Some("mcp")
    } else if path.starts_with("/admin/") {
        Some("admin")
    } else if path.starts_with("/auth/") {
        Some("auth")
    } else if path.starts_with("/oauth/") {
        Some("oauth")
    } else if path.starts_with("/.well-known/") {
        Some("discovery")
    } else {
        None
    }
}

/// The kind of MCP error in a JSON-RPC reply, if any.
pub fn jsonrpc_error_kind(body: &[u8]) -> Option<&'static str> {
    error_kind(&serde_json::from_slice(body).ok()?)
}

fn error_kind(reply: &Value) -> Option<&'static str> {
    if reply.get("error").is_some() {
        Some("jsonrpc-error")
    } else if reply.pointer("/result/isError") == Some(&Value::Bool(true)) {
        Some("tool-error")
    } else {
        None
    }
}

/// Adds the request's IDs to a JSON-RPC error's `data` (made an object when
/// absent), so an agent that only reads the error body still sees them. An
/// existing `data` that is not an object is left as it is, as is any reply
/// without an error object. True when the reply changed.
pub fn add_ids_to_error(reply: &mut Value, ids: &RequestIds) -> bool {
    let Some(data) = reply
        .get_mut("error")
        .and_then(Value::as_object_mut)
        .map(|e| e.entry("data").or_insert_with(|| Value::Object(Map::new())))
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    data.insert(DATA_REQUEST_ID.into(), Value::from(ids.request_id.as_str()));
    if let Some(client) = &ids.client_request_id {
        data.insert(DATA_CLIENT_REQUEST_ID.into(), Value::from(client.as_str()));
    }
    true
}

/// Reads a JSON reply held in memory on `/mcp` or `/mcp/hub` to tell an MCP
/// error, and adds the request's IDs to a JSON-RPC error's `data`. Streamed
/// (SSE) and large bodies are passed on unread and unchanged.
async fn annotate_jsonrpc(
    response: Response,
    ids: &RequestIds,
) -> (Response, Option<&'static str>) {
    let is_json = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let fits = response
        .body()
        .size_hint()
        .exact()
        .is_some_and(|n| n <= MAX_INSPECT_BYTES);
    if !is_json || !fits {
        return (response, None);
    }
    let (mut parts, body) = response.into_parts();
    match axum::body::to_bytes(body, MAX_INSPECT_BYTES as usize).await {
        Ok(bytes) => {
            let Ok(mut reply) = serde_json::from_slice::<Value>(&bytes) else {
                return (Response::from_parts(parts, Body::from(bytes)), None);
            };
            let kind = error_kind(&reply);
            let bytes = if add_ids_to_error(&mut reply, ids)
                && let Ok(changed) = serde_json::to_vec(&reply)
            {
                // The body grew: a length the handler set no longer holds.
                parts.headers.remove(CONTENT_LENGTH);
                Bytes::from(changed)
            } else {
                bytes
            };
            (Response::from_parts(parts, Body::from(bytes)), kind)
        }
        // An in-memory body does not fail to read; if one did, the client
        // would have got the same error.
        Err(_) => {
            let mut response = Response::from_parts(parts, Body::empty());
            *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            (response, None)
        }
    }
}

/// A refusal or failure answered by the gateway itself.
fn gateway_answer(status: StatusCode, reason: Option<String>) -> (Outcome, Option<String>) {
    match reason {
        Some(reason) => (Outcome::Rejected, Some(reason)),
        None if status.is_server_error() => (Outcome::Error, status_reason(status)),
        None => (Outcome::Rejected, status_reason(status)),
    }
}

fn is_error(status: StatusCode) -> bool {
    status.is_client_error() || status.is_server_error()
}

/// The outcome and reason of a finished request. `composed` is for `/mcp`
/// and the hub, whose reply the gateway builds from its inner calls (a
/// `tools/list` reaches every app, and some may fail without failing it).
fn classify(
    status: StatusCode,
    header_reason: Option<String>,
    last_call: Option<CallResult>,
    mcp_error: Option<&'static str>,
    composed: bool,
) -> (Outcome, Option<String>) {
    if composed {
        if is_error(status) {
            return gateway_answer(status, header_reason);
        }
        let Some(kind) = mcp_error else {
            return (Outcome::Ok, None);
        };
        // An error reply after a refused or failed app call says why.
        return match last_call {
            Some(call) if is_error(status_of(&call)) && call.forwarded => (Outcome::AppError, None),
            Some(call) if is_error(status_of(&call)) => {
                gateway_answer(status_of(&call), call.reason)
            }
            _ => (Outcome::McpError, Some(kind.to_string())),
        };
    }
    // A direct proxy request: its one call is the answer the client got.
    if let Some(call) = &last_call
        && call.forwarded
    {
        // The app answered; any rejection header on it is the app's.
        return if is_error(status) {
            (Outcome::AppError, None)
        } else {
            (Outcome::Ok, None)
        };
    }
    if is_error(status) {
        return gateway_answer(status, header_reason);
    }
    (Outcome::Ok, None)
}

fn status_of(call: &CallResult) -> StatusCode {
    StatusCode::from_u16(call.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

/// The in-memory request log: the most recent records, oldest first.
pub struct RequestLog {
    capacity: usize,
    records: Mutex<VecDeque<Record>>,
}

impl Default for RequestLog {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_CAPACITY)
    }
}

impl RequestLog {
    pub fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        RequestLog {
            capacity,
            records: Mutex::new(VecDeque::with_capacity(capacity)),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<Record>> {
        self.records.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn push(&self, record: Record) {
        let mut records = self.lock();
        if records.len() == self.capacity {
            records.pop_front();
        }
        records.push_back(record);
    }

    /// A copy of the records, oldest first.
    pub fn recent(&self) -> Vec<Record> {
        self.lock().iter().cloned().collect()
    }
}

fn emit(record: &Record) {
    tracing::info!(
        target: "amoeba_request",
        request_id = %record.request_id,
        client_request_id = record.client_request_id.as_deref().unwrap_or(""),
        request_id_source = ?record.request_id_source,
        method = %record.method,
        route = record.route,
        caller = record.caller.as_deref().unwrap_or("anonymous"),
        org = record.org.as_deref().unwrap_or("none"),
        services = %record.services.join(","),
        operation = record.operation.as_deref().unwrap_or(""),
        tools = %record.tools.join(","),
        status = record.status,
        outcome = ?record.outcome,
        reason = record.reason.as_deref().unwrap_or(""),
        wake_ms = ?record.wake_ms,
        upstream_ms = ?record.upstream_ms,
        total_ms = record.total_ms,
        calls = record.calls,
        "request"
    );
}

/// The outermost layer: every response gets exactly one `x-request-id`, and
/// every API request one record in [`AppState::requests`] and one
/// `amoeba_request` log line.
pub async fn request_record(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    let at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().try_into().unwrap_or(u64::MAX))
        .unwrap_or(0);
    let ids = assign_request_ids(&state.jwt_engine, req.headers()).await;
    let header = HeaderValue::from_str(&ids.request_id).expect("request IDs are header-safe");
    // Handlers see the main ID only; the caller's own is in the context.
    req.headers_mut().insert(REQUEST_ID_HEADER, header.clone());
    let method = req.method().to_string();
    let route = route_kind(req.uri().path());

    let ctx = RequestContext::new(&ids);
    let mut response = CURRENT.scope(ctx.clone(), next.run(req)).await;

    let mut mcp_error = None;
    if matches!(route, Some("mcp" | "hub")) {
        (response, mcp_error) = annotate_jsonrpc(response, &ids).await;
    }
    // Replaces any ID an app sent: the client sees the gateway's.
    response.headers_mut().insert(REQUEST_ID_HEADER, header);

    let Some(route) = route else {
        return response;
    };
    let status = response.status();
    let header_reason = rejection_reason(response.headers());
    let facts = std::mem::take(&mut *ctx.facts());
    let composed = matches!(route, "mcp" | "hub");
    let (outcome, reason) = classify(status, header_reason, facts.last_call, mcp_error, composed);
    let record = Record {
        request_id: ids.request_id,
        client_request_id: ids.client_request_id,
        request_id_source: ids.source,
        at_ms,
        method,
        route,
        caller: facts.caller,
        org: facts.org,
        services: facts.services,
        operation: facts.operation,
        tools: facts.tools,
        status: status.as_u16(),
        outcome,
        reason,
        wake_ms: facts.wake_ms,
        upstream_ms: facts.upstream_ms,
        total_ms: millis(started),
        calls: facts.calls,
    };
    emit(&record);
    state.requests.push(record);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_ids_are_bounded_and_header_safe() {
        assert!(is_valid_request_id("3f2b6c1e-8a4d-4f7e-9b0a-1c2d3e4f5a6b"));
        assert!(is_valid_request_id("01HZX3K7Q8V9W0Y1Z2A3B4C5D6"));
        assert!(is_valid_request_id("partner:job.42_a-b"));
        assert!(is_valid_request_id(&"a".repeat(MAX_REQUEST_ID_LEN)));
        assert!(!is_valid_request_id(""));
        assert!(!is_valid_request_id(&"a".repeat(MAX_REQUEST_ID_LEN + 1)));
        assert!(!is_valid_request_id("has space"));
        assert!(!is_valid_request_id("line\nbreak"));
        assert!(!is_valid_request_id("ünïcode"));
        assert!(!is_valid_request_id("a\"b"));
    }

    #[tokio::test]
    async fn amoeba_makes_the_id_and_keeps_a_callers_apart() {
        let jwt = crate::auth::jwt::local_engine("unit-secret");
        let mut headers = HeaderMap::new();
        let ids = assign_request_ids(&jwt, &headers).await;
        assert!(uuid::Uuid::parse_str(&ids.request_id).is_ok());
        assert_eq!(ids.client_request_id, None);
        assert_eq!(ids.source, IdSource::Amoeba);

        // A valid caller ID is kept apart; the main ID is still Amoeba's.
        headers.insert(REQUEST_ID_HEADER, HeaderValue::from_static("abc-123"));
        let ids = assign_request_ids(&jwt, &headers).await;
        assert_ne!(ids.request_id, "abc-123");
        assert_eq!(ids.client_request_id.as_deref(), Some("abc-123"));

        headers.insert(REQUEST_ID_HEADER, HeaderValue::from_static("bad id"));
        let ids = assign_request_ids(&jwt, &headers).await;
        assert_ne!(ids.request_id, "bad id");
        assert_eq!(ids.client_request_id, None, "an invalid ID is dropped");

        // Two values: which one is meant is unclear, so neither is kept.
        headers.insert(REQUEST_ID_HEADER, HeaderValue::from_static("one"));
        headers.append(REQUEST_ID_HEADER, HeaderValue::from_static("two"));
        let ids = assign_request_ids(&jwt, &headers).await;
        assert!(ids.request_id != "one" && ids.request_id != "two");
        assert_eq!(ids.client_request_id, None);
    }

    #[test]
    fn ids_go_into_error_data_but_leave_other_shapes_alone() {
        let ids = RequestIds {
            request_id: "amoeba-1".into(),
            client_request_id: Some("agent-1".into()),
            source: IdSource::Amoeba,
        };
        let mut reply =
            serde_json::json!({"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"x"}});
        assert!(add_ids_to_error(&mut reply, &ids));
        assert_eq!(reply["error"]["data"]["request_id"], "amoeba-1");
        assert_eq!(reply["error"]["data"]["client_request_id"], "agent-1");
        assert_eq!(reply["error"]["code"], -32601, "the error itself is kept");

        let mut kept =
            serde_json::json!({"error":{"code":1,"message":"x","data":{"retryable":true}}});
        assert!(add_ids_to_error(&mut kept, &ids));
        assert_eq!(kept["error"]["data"]["retryable"], true);

        let mut other = serde_json::json!({"error":{"code":1,"message":"x","data":"text"}});
        assert!(!add_ids_to_error(&mut other, &ids));
        assert_eq!(other["error"]["data"], "text");

        let mut result = serde_json::json!({"jsonrpc":"2.0","id":1,"result":{}});
        assert!(!add_ids_to_error(&mut result, &ids));
    }

    #[test]
    fn classifies_direct_and_composed_requests() {
        let call = |status, forwarded, reason: Option<&str>| {
            Some(CallResult {
                status,
                forwarded,
                reason: reason.map(str::to_string),
            })
        };
        let ok = StatusCode::OK;
        assert_eq!(
            classify(ok, None, call(200, true, None), None, false),
            (Outcome::Ok, None)
        );
        // The app's own rejection header is not a gateway refusal.
        assert_eq!(
            classify(
                StatusCode::FORBIDDEN,
                Some("role".into()),
                call(403, true, None),
                None,
                false
            ),
            (Outcome::AppError, None)
        );
        assert_eq!(
            classify(
                StatusCode::FORBIDDEN,
                Some("role".into()),
                call(403, false, Some("role")),
                None,
                false
            ),
            (Outcome::Rejected, Some("role".into()))
        );
        assert_eq!(
            classify(StatusCode::UNAUTHORIZED, None, None, None, false),
            (Outcome::Rejected, Some("unauthorized".into()))
        );
        assert_eq!(
            classify(
                StatusCode::BAD_GATEWAY,
                None,
                call(502, false, None),
                None,
                false
            ),
            (Outcome::Error, Some("bad-gateway".into()))
        );
        // The hub answers an inner refusal with HTTP 200 and isError.
        assert_eq!(
            classify(
                ok,
                None,
                call(403, false, Some("tool")),
                Some("tool-error"),
                true
            ),
            (Outcome::Rejected, Some("tool".into()))
        );
        assert_eq!(
            classify(ok, None, call(200, true, None), Some("tool-error"), true),
            (Outcome::McpError, Some("tool-error".into()))
        );
        assert_eq!(
            classify(ok, None, None, Some("jsonrpc-error"), true),
            (Outcome::McpError, Some("jsonrpc-error".into()))
        );
        // A tools/list that reached a failing app still succeeded.
        assert_eq!(
            classify(
                ok,
                None,
                call(503, false, Some("driver-start-failed")),
                None,
                true
            ),
            (Outcome::Ok, None)
        );
    }

    #[test]
    fn detects_jsonrpc_and_tool_errors() {
        assert_eq!(
            jsonrpc_error_kind(br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601}}"#),
            Some("jsonrpc-error")
        );
        assert_eq!(
            jsonrpc_error_kind(br#"{"jsonrpc":"2.0","id":1,"result":{"isError":true}}"#),
            Some("tool-error")
        );
        assert_eq!(
            jsonrpc_error_kind(br#"{"jsonrpc":"2.0","id":1,"result":{"content":[]}}"#),
            None
        );
        assert_eq!(jsonrpc_error_kind(b"not json"), None);
    }

    #[test]
    fn route_kinds() {
        assert_eq!(route_kind("/v1/svc/x"), Some("proxy"));
        assert_eq!(route_kind("/mcp"), Some("mcp"));
        assert_eq!(route_kind("/mcp/hub"), Some("hub"));
        assert_eq!(route_kind("/admin/apps"), Some("admin"));
        assert_eq!(route_kind("/healthz"), None);
        assert_eq!(route_kind("/assets/index.js"), None);
    }
}
