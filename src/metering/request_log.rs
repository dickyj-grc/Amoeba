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
use futures_util::Stream;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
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
/// Largest JSON-RPC reply read to tell an MCP error: a gateway-built one on
/// `/mcp` and the hub, or an MCP app's own through `/v1`.
const MAX_INSPECT_BYTES: u64 = 1024 * 1024;
/// Bytes all MCP replies read through `/v1` may hold at once. Each reply
/// keeps at most [`MAX_INSPECT_BYTES`]; past this total, a reply is passed
/// on unread (`over-budget`) instead of growing the gateway's memory with the
/// number of open requests.
pub const MAX_INSPECT_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
/// The `status` of a request that ended without a response, after nginx's
/// "client closed request"; no response with it is ever sent.
pub const NO_RESPONSE_STATUS: u16 = 499;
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

impl IdSource {
    pub fn as_str(self) -> &'static str {
        match self {
            IdSource::Amoeba => "amoeba",
            IdSource::TrustedService => "trusted_service",
        }
    }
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
    /// The request ended before its response headers were ready: the client
    /// went away, or the handler stopped. No response was sent.
    Incomplete,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Rejected => "rejected",
            Outcome::AppError => "app_error",
            Outcome::McpError => "mcp_error",
            Outcome::Error => "error",
            Outcome::Incomplete => "incomplete",
        }
    }
}

/// Whether an MCP reply with HTTP success was read for JSON-RPC and tool
/// errors. Anything but `checked` means its result is not known: HTTP
/// success alone never says the tool succeeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpCheck {
    /// The whole JSON body was read: `mcp_replies` has what it held.
    Checked,
    /// Nothing to read: 202 or 204, or an empty body (a notification).
    NoReply,
    /// A streamed reply (SSE), passed on unread.
    Stream,
    /// Larger than the inspection limit (1 MiB), passed on unread.
    TooLarge,
    /// Passed on unread: the gateway's total inspection budget
    /// ([`MAX_INSPECT_TOTAL_BYTES`]) was in use by other replies.
    OverBudget,
    /// Not a JSON-RPC response: another content type, bad JSON, or JSON of
    /// another shape.
    NotJsonrpc,
    /// The body did not reach its end: the client left, or the app's stream
    /// broke, while it was being passed on.
    Incomplete,
}

/// What a checked reply held: one JSON-RPC response, or a batch of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct McpReplies {
    /// Whether the reply was a batch (a JSON array).
    pub batch: bool,
    /// JSON-RPC responses in the reply.
    pub replies: u32,
    /// Responses with a JSON-RPC `error`.
    pub jsonrpc_errors: u32,
    /// Results marked `isError: true` (a tool's own failure).
    pub tool_errors: u32,
}

impl McpReplies {
    /// The record's `reason` for an MCP error, if the reply holds one:
    /// `jsonrpc-error` or `tool-error` when every failure is of that kind,
    /// `batch-partial` when a batch also has successes, `batch-error` when a
    /// batch fails with both kinds.
    pub fn error_reason(&self) -> Option<&'static str> {
        let failed = self.jsonrpc_errors + self.tool_errors;
        if failed == 0 {
            return None;
        }
        Some(if self.batch && failed < self.replies {
            "batch-partial"
        } else if self.tool_errors == 0 {
            "jsonrpc-error"
        } else if self.jsonrpc_errors == 0 {
            "tool-error"
        } else {
            "batch-error"
        })
    }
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
    /// For an MCP reply with HTTP success (`/mcp`, the hub, or a `POST` to
    /// an MCP app through `/v1`): whether its body was read. Absent for
    /// everything else.
    pub mcp_check: Option<McpCheck>,
    /// What a `checked` reply held.
    pub mcp_replies: Option<McpReplies>,
    /// What the work ledger did with this record when it was written:
    /// `queued` (pending until the writer commits it), `queue_full` or
    /// `writer_down` (dropped, counted as a `ledger.request_gap`). Absent
    /// when the ledger is off.
    pub ledger: Option<&'static str>,
    /// The app wake (cold start) this request waited on, if any: the
    /// `operation_id` of its lifecycle events. The last one when a request
    /// woke several apps.
    pub wake_id: Option<String>,
    /// Whether the request joined a wake another request had started
    /// (`false`: this request started it).
    pub wake_joined: Option<bool>,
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
    /// The verified subject and acting app, kept apart for the ledger.
    sub: Option<String>,
    via: Option<String>,
    services: Vec<String>,
    operation: Option<String>,
    tools: Vec<String>,
    wake_ms: Option<u64>,
    wake_id: Option<String>,
    wake_joined: Option<bool>,
    upstream_ms: Option<u64>,
    calls: u32,
    /// Whether the proxy call now running reached the app.
    forwarded: bool,
    last_call: Option<CallResult>,
    /// Whether the request is a `POST` to an MCP app, whose reply is
    /// JSON-RPC.
    mcp_call: bool,
    /// The JSON-RPC method of an MCP request (the first, for a batch); for
    /// metrics only, never stored.
    mcp_method: Option<String>,
    /// Each wake the request waited on; for metrics only. The record keeps
    /// their total time and the last one's ID.
    wakes: Vec<Wake>,
}

/// What a request's wait for a sleeping app came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeResult {
    Ok,
    /// The app did not start, or did not become ready in time.
    Failed,
    /// The start outlasted the wait; the caller was told to retry.
    Pending,
}

/// One wake a request waited on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wake {
    pub service: String,
    pub ms: u64,
    /// Whether another request had started it.
    pub joined: bool,
    pub result: WakeResult,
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
    CURRENT.try_with(|ctx| ctx.source.as_str()).ok()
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
    let (sub, via) = (claims.sub.clone(), claims.via.clone());
    with_facts(|f| {
        f.caller = Some(caller);
        f.org = org;
        f.sub = Some(sub);
        f.via = via;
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

/// Adds the time spent waking `service` and what came of it. One request can
/// wake several apps (`/mcp` `tools/list`) and still succeed when one fails.
pub fn note_wake(service: &str, since: Instant, joined: bool, result: WakeResult) {
    let ms = millis(since);
    let service: String = service.chars().take(MAX_NAME_LEN).collect();
    with_facts(|f| {
        f.wake_ms = Some(f.wake_ms.unwrap_or(0).saturating_add(ms));
        f.wakes.push(Wake {
            service,
            ms,
            joined,
            result,
        });
    });
}

/// Notes the wake (cold start operation) this request waited on, and
/// whether it joined one another request started.
pub fn note_wake_operation(operation_id: &str, joined: bool) {
    let id = operation_id.to_string();
    with_facts(|f| {
        f.wake_id = Some(id);
        f.wake_joined = Some(joined);
    });
}

/// Notes the JSON-RPC method of an MCP request; the first one noted stays.
pub fn note_mcp_method(method: &str) {
    let method: String = method.chars().take(MAX_NAME_LEN).collect();
    with_facts(|f| {
        f.mcp_method.get_or_insert(method);
    });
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

/// Marks the request as a `POST` to an MCP app, so a direct `/v1` reply
/// is read for MCP errors.
pub fn note_mcp_call() {
    with_facts(|f| f.mcp_call = true);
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

/// The kind of MCP error in a JSON-RPC reply or batch, if any (see
/// [`McpReplies::error_reason`]).
pub fn jsonrpc_error_kind(body: &[u8]) -> Option<&'static str> {
    inspect_reply(&serde_json::from_slice(body).ok()?)
        .1?
        .error_reason()
}

/// Reads a parsed reply body: one JSON-RPC response or a non-empty batch of
/// them. Each must be an object with `result` or `error`; anything else
/// makes the whole reply `not-jsonrpc`, so it is never counted as success.
fn inspect_reply(reply: &Value) -> (McpCheck, Option<McpReplies>) {
    let (batch, items) = match reply {
        Value::Array(items) if !items.is_empty() => (true, items.as_slice()),
        Value::Object(_) => (false, std::slice::from_ref(reply)),
        _ => return (McpCheck::NotJsonrpc, None),
    };
    let mut found = McpReplies {
        batch,
        ..McpReplies::default()
    };
    for item in items {
        let Some(item) = item.as_object() else {
            return (McpCheck::NotJsonrpc, None);
        };
        if item.contains_key("error") {
            found.jsonrpc_errors += 1;
        } else if let Some(result) = item.get("result") {
            if result.get("isError") == Some(&Value::Bool(true)) {
                found.tool_errors += 1;
            }
        } else {
            return (McpCheck::NotJsonrpc, None);
        }
        found.replies += 1;
    }
    (McpCheck::Checked, Some(found))
}

fn inspect_bytes(body: &[u8]) -> (McpCheck, Option<McpReplies>) {
    match serde_json::from_slice::<Value>(body) {
        Ok(reply) => inspect_reply(&reply),
        Err(_) => (McpCheck::NotJsonrpc, None),
    }
}

/// How an MCP reply's body can be read, from its headers alone.
enum ReplyBody {
    /// JSON within the limit, or of unknown length: read it as it passes.
    Json,
    /// Nothing to read, or not readable: the check is already known.
    Known(McpCheck),
}

fn reply_body(status: StatusCode, headers: &HeaderMap) -> ReplyBody {
    let length = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if status == StatusCode::ACCEPTED || status == StatusCode::NO_CONTENT || length == Some(0) {
        ReplyBody::Known(McpCheck::NoReply)
    } else if content_type.starts_with("text/event-stream") {
        ReplyBody::Known(McpCheck::Stream)
    } else if !content_type.starts_with("application/json") {
        ReplyBody::Known(McpCheck::NotJsonrpc)
    } else if length.is_some_and(|n| n > MAX_INSPECT_BYTES) {
        ReplyBody::Known(McpCheck::TooLarge)
    } else {
        ReplyBody::Json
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
) -> (Response, McpCheck, Option<McpReplies>) {
    let is_json = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let size = response.body().size_hint().exact();
    if !is_json {
        let check = match reply_body(response.status(), response.headers()) {
            ReplyBody::Known(check) => check,
            ReplyBody::Json => McpCheck::NotJsonrpc,
        };
        return (response, check, None);
    }
    if !size.is_some_and(|n| n <= MAX_INSPECT_BYTES) {
        return (response, McpCheck::TooLarge, None);
    }
    let (mut parts, body) = response.into_parts();
    match axum::body::to_bytes(body, MAX_INSPECT_BYTES as usize).await {
        Ok(bytes) => {
            let Ok(mut reply) = serde_json::from_slice::<Value>(&bytes) else {
                return (
                    Response::from_parts(parts, Body::from(bytes)),
                    McpCheck::NotJsonrpc,
                    None,
                );
            };
            let (check, replies) = inspect_reply(&reply);
            let bytes = if add_ids_to_error(&mut reply, ids)
                && let Ok(changed) = serde_json::to_vec(&reply)
            {
                // The body grew: a length the handler set no longer holds.
                parts.headers.remove(CONTENT_LENGTH);
                Bytes::from(changed)
            } else {
                bytes
            };
            (
                Response::from_parts(parts, Body::from(bytes)),
                check,
                replies,
            )
        }
        // An in-memory body does not fail to read; if one did, the client
        // would have got the same error.
        Err(_) => {
            let mut response = Response::from_parts(parts, Body::empty());
            *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
            (response, McpCheck::Incomplete, None)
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
        // The app answered; any rejection header on it is the app's. A
        // JSON-RPC or tool error in a read MCP reply makes HTTP success an
        // MCP error.
        return if is_error(status) {
            (Outcome::AppError, None)
        } else if let Some(kind) = mcp_error {
            (Outcome::McpError, Some(kind.to_string()))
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
    /// Numbers each record of this process once, for the ledger's
    /// `(instance_id, record_seq)` key.
    next_seq: AtomicU64,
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
            next_seq: AtomicU64::new(0),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// The next record number of this process, from 1.
    pub fn next_record_seq(&self) -> u64 {
        self.next_seq.fetch_add(1, Ordering::Relaxed) + 1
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
        mcp_check = record.mcp_check.map(McpCheck::as_str).unwrap_or(""),
        mcp_replies = record.mcp_replies.map(|r| r.replies),
        mcp_jsonrpc_errors = record.mcp_replies.map(|r| r.jsonrpc_errors),
        mcp_tool_errors = record.mcp_replies.map(|r| r.tool_errors),
        ledger = record.ledger.unwrap_or(""),
        "request"
    );
}

impl McpCheck {
    pub fn as_str(self) -> &'static str {
        match self {
            McpCheck::Checked => "checked",
            McpCheck::NoReply => "no-reply",
            McpCheck::Stream => "stream",
            McpCheck::TooLarge => "too-large",
            McpCheck::OverBudget => "over-budget",
            McpCheck::NotJsonrpc => "not-jsonrpc",
            McpCheck::Incomplete => "incomplete",
        }
    }
}

/// What the response headers said, kept for a record written later.
struct Head {
    status: StatusCode,
    header_reason: Option<String>,
    total_ms: u64,
}

/// Writes the request's one record. It is written when the outcome is known
/// or, if the request is dropped first, by `Drop` as `incomplete`; either
/// way exactly once, so a request never has two records or none.
struct Recorder {
    state: Arc<AppState>,
    record_seq: u64,
    ids: RequestIds,
    ctx: RequestContext,
    at_ms: u64,
    method: String,
    route: &'static str,
    started: Instant,
    written: bool,
}

impl Recorder {
    fn mcp_reply_from_app(&self) -> bool {
        let facts = self.ctx.facts();
        facts.mcp_call && facts.last_call.as_ref().is_some_and(|c| c.forwarded)
    }

    fn finish(&mut self, head: &Head, check: Option<McpCheck>, replies: Option<McpReplies>) {
        let facts = std::mem::take(&mut *self.ctx.facts());
        let composed = matches!(self.route, "mcp" | "hub");
        let mcp_error = replies.and_then(|r| r.error_reason());
        let (outcome, reason) = classify(
            head.status,
            head.header_reason.clone(),
            facts.last_call.clone(),
            mcp_error,
            composed,
        );
        self.write(
            facts,
            head.status.as_u16(),
            outcome,
            reason,
            head.total_ms,
            check,
            replies,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn write(
        &mut self,
        facts: Facts,
        status: u16,
        outcome: Outcome,
        reason: Option<String>,
        total_ms: u64,
        mcp_check: Option<McpCheck>,
        mcp_replies: Option<McpReplies>,
    ) {
        if std::mem::replace(&mut self.written, true) {
            return;
        }
        let record = Record {
            request_id: self.ids.request_id.clone(),
            client_request_id: self.ids.client_request_id.clone(),
            request_id_source: self.ids.source,
            at_ms: self.at_ms,
            method: std::mem::take(&mut self.method),
            route: self.route,
            caller: facts.caller,
            org: facts.org,
            services: facts.services,
            operation: facts.operation,
            tools: facts.tools,
            status,
            outcome,
            reason,
            wake_ms: facts.wake_ms,
            wake_id: facts.wake_id.clone(),
            wake_joined: facts.wake_joined,
            upstream_ms: facts.upstream_ms,
            total_ms,
            calls: facts.calls,
            mcp_check,
            mcp_replies,
            ledger: None,
        };
        // The same one record, stored by the work ledger when it is on; the
        // queue never blocks, so the response is never held for it.
        let mut record = record;
        if let Some(ledger) = self.state.ledger.get() {
            record.ledger =
                Some(ledger.record_request(self.record_seq, &record, facts.sub, facts.via));
        }
        if let Some(metrics) = self.state.metrics.get() {
            let extra = crate::metering::metrics::Extra {
                mcp_method: facts.mcp_method,
                wakes: facts.wakes,
            };
            let catalog = self.state.catalog.load();
            metrics.observe(&record, &extra, |tool| {
                record.services.iter().any(|name| {
                    catalog
                        .services
                        .get(name)
                        .and_then(|s| s.tools.as_ref())
                        .is_some_and(|pins| crate::apps::tools::is_approved(pins, tool))
                })
            });
        }
        emit(&record);
        self.state.requests.push(record);
    }
}

impl Drop for Recorder {
    /// The request was dropped before its response headers: the client went
    /// away (hyper drops the handler), or the handler stopped.
    fn drop(&mut self) {
        if self.written {
            return;
        }
        let facts = std::mem::take(&mut *self.ctx.facts());
        let total_ms = millis(self.started);
        self.write(
            facts,
            NO_RESPONSE_STATUS,
            Outcome::Incomplete,
            Some("no-response".into()),
            total_ms,
            None,
            None,
        );
    }
}

/// Bytes held by MCP reply copies at once, across all requests.
pub struct InspectBudget {
    in_use: AtomicU64,
    limit: u64,
}

impl InspectBudget {
    pub const fn new(limit: u64) -> Self {
        InspectBudget {
            in_use: AtomicU64::new(0),
            limit,
        }
    }

    /// Takes `n` bytes if they fit; false (nothing taken) otherwise.
    pub fn try_take(&self, n: u64) -> bool {
        self.in_use
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                cur.checked_add(n).filter(|total| *total <= self.limit)
            })
            .is_ok()
    }

    pub fn give_back(&self, n: u64) {
        self.in_use.fetch_sub(n, Ordering::AcqRel);
    }

    pub fn in_use(&self) -> u64 {
        self.in_use.load(Ordering::Acquire)
    }
}

/// The gateway's one inspection budget.
pub static INSPECT_BUDGET: InspectBudget = InspectBudget::new(MAX_INSPECT_TOTAL_BYTES);

/// An MCP app's JSON reply on its way to the client through `/v1`: each
/// chunk is passed on as it arrives, and a copy of up to 1 MiB is kept to
/// read once the body ends. The record is written then, or as `incomplete`
/// when the body breaks or is dropped first.
struct Observed<S> {
    inner: S,
    /// The bytes so far; `None` once over the limit or the budget.
    copy: Option<Vec<u8>>,
    /// Bytes of [`INSPECT_BUDGET`] this copy holds.
    reserved: u64,
    /// The copy was given up because the budget was in use.
    over_budget: bool,
    /// The `content-length` the app declared, if any: the body is complete
    /// once that much has passed, even if the server never asks for more.
    declared: Option<u64>,
    passed: u64,
    pending: Option<(Recorder, Head)>,
}

impl<S> Observed<S> {
    fn end(&mut self, check: McpCheck, replies: Option<McpReplies>) {
        self.release();
        if let Some((mut recorder, head)) = self.pending.take() {
            recorder.finish(&head, Some(check), replies);
        }
    }

    /// Drops the copy and gives its bytes back to the budget.
    fn release(&mut self) {
        self.copy = None;
        INSPECT_BUDGET.give_back(std::mem::take(&mut self.reserved));
    }

    /// Keeps `chunk` in the copy if it fits the per-reply limit and the
    /// gateway's budget; gives the copy up otherwise.
    fn keep(&mut self, chunk: &[u8]) {
        let Some(copy) = &self.copy else {
            return;
        };
        let n = chunk.len() as u64;
        if copy.len() as u64 + n > MAX_INSPECT_BYTES {
            self.release();
        } else if INSPECT_BUDGET.try_take(n) {
            self.reserved += n;
            if let Some(copy) = &mut self.copy {
                copy.extend_from_slice(chunk);
            }
        } else {
            self.over_budget = true;
            self.release();
        }
    }

    /// The body is complete: read the copy.
    fn complete(&mut self) {
        let (check, replies) = match self.copy.take() {
            Some(copy) if copy.is_empty() => (McpCheck::NoReply, None),
            Some(copy) => inspect_bytes(&copy),
            None if self.over_budget => (McpCheck::OverBudget, None),
            None => (McpCheck::TooLarge, None),
        };
        self.end(check, replies);
    }
}

impl<S> Stream for Observed<S>
where
    S: Stream<Item = Result<Bytes, axum::Error>> + Unpin,
{
    type Item = Result<Bytes, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        let item = match Pin::new(&mut this.inner).poll_next(cx) {
            Poll::Ready(item) => item,
            Poll::Pending => return Poll::Pending,
        };
        match &item {
            Some(Ok(chunk)) => {
                this.keep(chunk);
                this.passed = this.passed.saturating_add(chunk.len() as u64);
                if this.declared == Some(this.passed) {
                    this.complete();
                }
            }
            Some(Err(_)) => this.end(McpCheck::Incomplete, None),
            None => this.complete(),
        }
        Poll::Ready(item)
    }
}

impl<S> Drop for Observed<S> {
    fn drop(&mut self) {
        self.end(McpCheck::Incomplete, None);
    }
}

/// The outermost layer: every response gets exactly one `x-request-id`, and
/// every API request one record in [`AppState::requests`] and one
/// `amoeba_request` log line, written once: when the response headers are
/// ready, after the body for an MCP app's JSON reply through `/v1`, or as
/// `incomplete` when the request is dropped first.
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
    let route = route_kind(req.uri().path());
    // The record exists before the token check that settles the IDs, so a
    // request dropped during that check is still recorded once. Until then
    // it holds a fresh Amoeba ID, which nothing else has seen, and no
    // caller-supplied ID.
    let provisional = RequestIds {
        request_id: new_request_id(),
        client_request_id: None,
        source: IdSource::Amoeba,
    };
    let mut recorder = route.map(|route| Recorder {
        state: state.clone(),
        record_seq: state.requests.next_record_seq(),
        ctx: RequestContext::new(&provisional),
        ids: provisional,
        at_ms,
        method: req.method().to_string(),
        route,
        started,
        written: false,
    });
    let ids = assign_request_ids(&state.jwt_engine, req.headers()).await;
    let header = HeaderValue::from_str(&ids.request_id).expect("request IDs are header-safe");
    // Handlers see the main ID only; the caller's own is in the context.
    req.headers_mut().insert(REQUEST_ID_HEADER, header.clone());

    let ctx = RequestContext::new(&ids);
    if let Some(recorder) = &mut recorder {
        recorder.ids = ids.clone();
        recorder.ctx = ctx.clone();
    }
    let mut response = CURRENT.scope(ctx.clone(), next.run(req)).await;

    let mut inspected = None;
    if matches!(route, Some("mcp" | "hub")) {
        let (annotated, check, replies) = annotate_jsonrpc(response, &ids).await;
        response = annotated;
        inspected = Some((check, replies));
    }
    // Replaces any ID an app sent: the client sees the gateway's.
    response.headers_mut().insert(REQUEST_ID_HEADER, header);

    let Some(mut recorder) = recorder.take() else {
        return response;
    };
    let status = response.status();
    let head = Head {
        status,
        header_reason: rejection_reason(response.headers()),
        total_ms: millis(started),
    };
    if !status.is_success() {
        recorder.finish(&head, None, None);
        return response;
    }
    if let Some((check, replies)) = inspected {
        recorder.finish(&head, Some(check), replies);
        return response;
    }
    if recorder.route == "proxy" && recorder.mcp_reply_from_app() {
        match reply_body(status, response.headers()) {
            ReplyBody::Known(check) => recorder.finish(&head, Some(check), None),
            ReplyBody::Json => {
                // Read as it passes, never held: the record waits for the end.
                let (parts, body) = response.into_parts();
                let declared = parts
                    .headers
                    .get(CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok());
                let observed = Observed {
                    inner: body.into_data_stream(),
                    copy: Some(Vec::new()),
                    reserved: 0,
                    over_budget: false,
                    declared,
                    passed: 0,
                    pending: Some((recorder, head)),
                };
                return Response::from_parts(parts, Body::from_stream(observed));
            }
        }
        return response;
    }
    recorder.finish(&head, None, None);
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
    fn reads_single_and_batch_replies() {
        let read = |v: Value| inspect_reply(&v);
        let replies = |batch, replies, jsonrpc_errors, tool_errors| {
            (
                McpCheck::Checked,
                Some(McpReplies {
                    batch,
                    replies,
                    jsonrpc_errors,
                    tool_errors,
                }),
            )
        };
        let ok = serde_json::json!({"jsonrpc":"2.0","id":1,"result":{"content":[]}});
        let tool = serde_json::json!({"jsonrpc":"2.0","id":2,"result":{"isError":true}});
        let rpc = serde_json::json!({"jsonrpc":"2.0","id":3,"error":{"code":-32602}});
        assert_eq!(read(ok.clone()), replies(false, 1, 0, 0));
        assert_eq!(read(tool.clone()), replies(false, 1, 0, 1));
        assert_eq!(read(rpc.clone()), replies(false, 1, 1, 0));
        assert_eq!(
            read(serde_json::json!([ok, tool, rpc])),
            replies(true, 3, 1, 1)
        );
        // `isError` that is not exactly `true` is not a tool error.
        assert_eq!(
            read(serde_json::json!({"id":1,"result":{"isError":"true"}})),
            replies(false, 1, 0, 0)
        );
        // Not JSON-RPC: never counted as success.
        for other in [
            serde_json::json!([]),
            serde_json::json!([ok.clone(), "x"]),
            serde_json::json!({"jsonrpc":"2.0","id":1}),
            serde_json::json!("text"),
            serde_json::json!(null),
        ] {
            assert_eq!(read(other.clone()), (McpCheck::NotJsonrpc, None), "{other}");
        }
        assert_eq!(inspect_bytes(b"{not json"), (McpCheck::NotJsonrpc, None));
    }

    #[test]
    fn mcp_error_reasons_tell_batches_apart() {
        let r = |batch, replies, jsonrpc_errors, tool_errors| {
            McpReplies {
                batch,
                replies,
                jsonrpc_errors,
                tool_errors,
            }
            .error_reason()
        };
        assert_eq!(r(false, 1, 0, 0), None);
        assert_eq!(r(false, 1, 1, 0), Some("jsonrpc-error"));
        assert_eq!(r(false, 1, 0, 1), Some("tool-error"));
        assert_eq!(r(true, 3, 0, 0), None);
        assert_eq!(r(true, 3, 1, 0), Some("batch-partial"));
        assert_eq!(r(true, 3, 1, 1), Some("batch-partial"));
        assert_eq!(r(true, 2, 2, 0), Some("jsonrpc-error"));
        assert_eq!(r(true, 2, 0, 2), Some("tool-error"));
        assert_eq!(r(true, 2, 1, 1), Some("batch-error"));
        assert_eq!(
            jsonrpc_error_kind(br#"[{"id":1,"result":{}},{"id":2,"error":{}}]"#),
            Some("batch-partial")
        );
    }

    #[test]
    fn reply_headers_decide_what_can_be_read() {
        let check = |status: u16, headers: &[(&str, &str)]| {
            let mut map = HeaderMap::new();
            for (name, value) in headers {
                map.insert(
                    axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    HeaderValue::from_str(value).unwrap(),
                );
            }
            match reply_body(StatusCode::from_u16(status).unwrap(), &map) {
                ReplyBody::Json => None,
                ReplyBody::Known(check) => Some(check),
            }
        };
        let json = ("content-type", "application/json");
        assert_eq!(
            check(200, &[json]),
            None,
            "chunked JSON is read as it passes"
        );
        assert_eq!(check(200, &[json, ("content-length", "1048576")]), None);
        assert_eq!(
            check(200, &[("content-type", "application/json; charset=utf-8")]),
            None
        );
        assert_eq!(
            check(200, &[json, ("content-length", "1048577")]),
            Some(McpCheck::TooLarge)
        );
        assert_eq!(
            check(200, &[("content-type", "text/event-stream")]),
            Some(McpCheck::Stream)
        );
        assert_eq!(check(202, &[json]), Some(McpCheck::NoReply));
        assert_eq!(check(204, &[]), Some(McpCheck::NoReply));
        assert_eq!(
            check(200, &[json, ("content-length", "0")]),
            Some(McpCheck::NoReply)
        );
        assert_eq!(
            check(200, &[("content-type", "text/html")]),
            Some(McpCheck::NotJsonrpc)
        );
        assert_eq!(check(200, &[]), Some(McpCheck::NotJsonrpc));
    }

    #[test]
    fn a_read_mcp_error_makes_direct_success_an_mcp_error() {
        let forwarded = Some(CallResult {
            status: 200,
            forwarded: true,
            reason: None,
        });
        assert_eq!(
            classify(
                StatusCode::OK,
                None,
                forwarded.clone(),
                Some("tool-error"),
                false
            ),
            (Outcome::McpError, Some("tool-error".into()))
        );
        assert_eq!(
            classify(StatusCode::OK, None, forwarded, None, false),
            (Outcome::Ok, None)
        );
        // An HTTP error from the app stays the app's, whatever its body.
        assert_eq!(
            classify(
                StatusCode::BAD_REQUEST,
                None,
                Some(CallResult {
                    status: 400,
                    forwarded: true,
                    reason: None
                }),
                Some("jsonrpc-error"),
                false
            ),
            (Outcome::AppError, None)
        );
    }

    #[test]
    fn the_inspection_budget_is_bounded_and_given_back() {
        let budget = InspectBudget::new(10);
        assert!(budget.try_take(6));
        assert!(!budget.try_take(5), "over the total: nothing taken");
        assert_eq!(budget.in_use(), 6);
        assert!(budget.try_take(4));
        assert!(!budget.try_take(1));
        budget.give_back(6);
        assert!(budget.try_take(5));
        assert_eq!(budget.in_use(), 9);
        assert!(!budget.try_take(u64::MAX), "no overflow");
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
