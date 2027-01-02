//! MCP protocol revisions for the gateway's own MCP servers, `POST /mcp`
//! ([`crate::routing::installed_mcp`]) and `/mcp/hub`
//! ([`crate::routing::hub`]).
//!
//! Both endpoints are dual-era. A legacy client (2024-11-05 to 2025-11-25)
//! opens with `initialize` and is answered as before. A modern client
//! (2026-07-28) sends no handshake: every request carries its protocol
//! version and client capabilities in `params._meta`, mirrored in the
//! `MCP-Protocol-Version`, `Mcp-Method` and `Mcp-Name` headers.
//! [`negotiate`] tells the two apart and checks a modern request;
//! [`RequestContext::complete`] adds what 2026-07-28 asks of every result.
//!
//! It also holds the multi round-trip request (MRTR) plumbing: an
//! [`InputRequiredResult`](input_required) asks the client for input, and
//! [`StateSigner`] seals the `requestState` the client echoes back on the
//! retry, so a tool can ask the user something without the gateway keeping
//! state between requests.

use axum::{
    body::Body,
    http::{HeaderMap, StatusCode},
    response::Response,
};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The stateless revision: no handshake, per-request `_meta`.
pub const MODERN: &str = "2026-07-28";
/// Every revision that opens with `initialize`. A request whose
/// `MCP-Protocol-Version` header names one of these is a legacy request,
/// even if this endpoint does not speak that revision.
const HANDSHAKE_REVISIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// `_meta` keys of SEP-2575.
pub const PROTOCOL_VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
pub const CLIENT_CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
pub const SERVER_INFO_KEY: &str = "io.modelcontextprotocol/serverInfo";

/// JSON-RPC codes 2026-07-28 reserves for the protocol.
pub const HEADER_MISMATCH: i64 = -32020;
pub const MISSING_REQUIRED_CLIENT_CAPABILITY: i64 = -32021;
pub const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;
pub const INVALID_PARAMS: i64 = -32602;
pub const METHOD_NOT_FOUND: i64 = -32601;

/// Methods whose `Mcp-Name` header mirrors `params.name` or `params.uri`.
const NAMED_METHODS: &[&str] = &["tools/call", "prompts/get", "resources/read"];

/// One of the gateway's MCP servers: who it is and which revisions it
/// speaks. `versions` is newest first; the revisions before [`MODERN`] are
/// the ones `initialize` may settle on.
pub struct Server {
    pub name: &'static str,
    pub title: Option<&'static str>,
    pub versions: &'static [&'static str],
}

impl Server {
    /// The `Implementation` object both eras use to name the server.
    pub fn info(&self) -> Value {
        let mut info = json!({"name": self.name, "version": env!("CARGO_PKG_VERSION")});
        if let Some(title) = self.title {
            info["title"] = json!(title);
        }
        info
    }

    /// Revisions an `initialize` handshake may settle on, newest first.
    fn handshake_versions(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.versions.iter().copied().filter(|v| *v != MODERN)
    }

    /// The version `initialize` answers with: the client's, when it is a
    /// handshake revision this server speaks, else the newest of those.
    /// A client asking for 2026-07-28 through `initialize` is a legacy
    /// client, so it also gets the newest handshake revision.
    pub fn initialize_version(&self, asked: Option<&str>) -> &'static str {
        let newest = self.handshake_versions().next().unwrap_or("2025-11-25");
        self.handshake_versions()
            .find(|v| Some(*v) == asked)
            .unwrap_or(newest)
    }

    /// `server/discover`: versions, capabilities and identity. The caller
    /// adds caching hints through [`RequestContext::complete`].
    pub fn discover(&self, capabilities: Value, instructions: Option<&str>) -> Value {
        let mut result = json!({
            "supportedVersions": self.versions,
            "capabilities": capabilities,
        });
        if let Some(text) = instructions {
            result["instructions"] = json!(text);
        }
        result
    }
}

/// How a request was made and what its client can do.
#[derive(Debug, Clone, PartialEq)]
pub struct RequestContext {
    /// The revision named in `_meta`, or `None` for a legacy request that
    /// relies on an earlier `initialize`.
    pub version: Option<String>,
    /// `io.modelcontextprotocol/clientCapabilities`; empty for legacy.
    pub client_capabilities: Value,
}

/// How long a result may be reused, and by whom (2026-07-28 caching).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cache {
    pub ttl: Duration,
    /// `public` when every caller gets the same answer, else `private`.
    pub public: bool,
}

impl RequestContext {
    pub fn legacy() -> Self {
        RequestContext {
            version: None,
            client_capabilities: json!({}),
        }
    }

    /// The request speaks 2026-07-28: no handshake methods, and results
    /// carry `resultType`, server identity and caching hints.
    pub fn is_modern(&self) -> bool {
        self.version.as_deref() == Some(MODERN)
    }

    /// Whether the client declared `capability` (`elicitation`,
    /// `sampling`, `roots`) on this request.
    pub fn client_has(&self, capability: &str) -> bool {
        self.client_capabilities
            .get(capability)
            .is_some_and(|c| !c.is_null())
    }

    /// Finishes a complete result for this request's revision. A modern
    /// result gets `resultType: "complete"` (unless it already has a type),
    /// the server's identity in `_meta`, and, when `cache` is given and the
    /// result is complete, `ttlMs` and `cacheScope`. Legacy results are
    /// returned unchanged.
    pub fn complete(&self, server: &Server, mut result: Value, cache: Option<Cache>) -> Value {
        if !self.is_modern() {
            return result;
        }
        let Some(object) = result.as_object_mut() else {
            return result;
        };
        let kind = object
            .entry("resultType")
            .or_insert_with(|| json!("complete"))
            .clone();
        let meta = object
            .entry("_meta")
            .or_insert_with(|| json!({}))
            .as_object_mut();
        if let Some(meta) = meta {
            meta.insert(SERVER_INFO_KEY.into(), server.info());
        }
        if let Some(cache) = cache
            && kind == "complete"
        {
            object.insert("ttlMs".into(), json!(cache.ttl.as_millis() as u64));
            object.insert(
                "cacheScope".into(),
                json!(if cache.public { "public" } else { "private" }),
            );
        }
        result
    }
}

/// A JSON-RPC error with the HTTP status it travels with.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub status: StatusCode,
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        RpcError {
            status: StatusCode::OK,
            code,
            message: message.into(),
            data: None,
        }
    }

    fn bad_request(code: i64, message: impl Into<String>, data: Option<Value>) -> Self {
        RpcError {
            status: StatusCode::BAD_REQUEST,
            code,
            message: message.into(),
            data,
        }
    }

    /// `-32601`. A modern request gets HTTP 404 with it, so a client can
    /// tell a missing method from a server that does not speak 2026-07-28.
    pub fn method_not_found(ctx: &RequestContext, method: &str) -> Self {
        let mut error = RpcError::new(METHOD_NOT_FOUND, format!("Method not found: {method}"));
        if ctx.version.is_some() {
            error.status = StatusCode::NOT_FOUND;
        }
        error
    }

    /// `-32021`: the request needs a client capability it did not declare.
    pub fn missing_capability(capabilities: &[&str]) -> Self {
        let required: Map<String, Value> = capabilities
            .iter()
            .map(|c| ((*c).to_string(), json!({})))
            .collect();
        RpcError::bad_request(
            MISSING_REQUIRED_CLIENT_CAPABILITY,
            format!(
                "Missing required client capability: {}",
                capabilities.join(", ")
            ),
            Some(json!({"requiredCapabilities": required})),
        )
    }

    pub fn into_response(self, id: &Value) -> Response {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(data) = self.data {
            error["data"] = data;
        }
        json_response(
            self.status,
            json!({"jsonrpc": "2.0", "id": id, "error": error}),
        )
    }
}

pub fn result_response(id: &Value, result: Value) -> Response {
    json_response(
        StatusCode::OK,
        json!({"jsonrpc": "2.0", "id": id, "result": result}),
    )
}

fn json_response(status: StatusCode, body: Value) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Decodes the `=?base64?…?=` form a client uses for a header value that
/// is not plain ASCII; other values are taken as they are.
fn decode_header_value(value: &str) -> Option<String> {
    match value
        .strip_prefix("=?base64?")
        .and_then(|v| v.strip_suffix("?="))
    {
        Some(encoded) => STANDARD
            .decode(encoded)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok()),
        None => Some(value.to_string()),
    }
}

/// Decides the era of one JSON-RPC request and, for a request that names
/// its revision in `_meta`, checks it as 2026-07-28 requires.
///
/// A request is legacy when nothing in it asks for per-request metadata:
/// no `_meta` protocol version, no `MCP-Protocol-Version` header other
/// than a handshake revision, and not `server/discover`. Otherwise it must
/// carry the required `_meta` fields (`-32602`), a matching
/// `MCP-Protocol-Version` header (`-32020`), a revision this server speaks
/// (`-32022`), and on 2026-07-28 the `Mcp-Method` and `Mcp-Name` headers
/// (`-32020`). Each of these is HTTP 400.
pub fn negotiate(
    server: &Server,
    headers: &HeaderMap,
    message: &Value,
) -> Result<RequestContext, RpcError> {
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let meta = message.pointer("/params/_meta");
    let meta_version = meta.and_then(|m| m.get(PROTOCOL_VERSION_KEY));
    let header_version = header(headers, "mcp-protocol-version");
    let legacy_header = header_version.is_none_or(|v| HANDSHAKE_REVISIONS.contains(&v));
    if meta_version.is_none() && legacy_header && method != "server/discover" {
        return Ok(RequestContext::legacy());
    }

    let Some(meta) = meta.and_then(Value::as_object) else {
        return Err(RpcError::bad_request(
            INVALID_PARAMS,
            "Invalid params: _meta is required",
            None,
        ));
    };
    let Some(version) = meta.get(PROTOCOL_VERSION_KEY).and_then(Value::as_str) else {
        return Err(RpcError::bad_request(
            INVALID_PARAMS,
            format!("Invalid params: _meta must name {PROTOCOL_VERSION_KEY}"),
            None,
        ));
    };
    let Some(capabilities) = meta.get(CLIENT_CAPABILITIES_KEY).filter(|c| c.is_object()) else {
        return Err(RpcError::bad_request(
            INVALID_PARAMS,
            format!("Invalid params: _meta must carry {CLIENT_CAPABILITIES_KEY}"),
            None,
        ));
    };
    match header_version {
        None => {
            return Err(RpcError::bad_request(
                HEADER_MISMATCH,
                "Header mismatch: MCP-Protocol-Version header is missing",
                None,
            ));
        }
        Some(h) if h != version => {
            return Err(RpcError::bad_request(
                HEADER_MISMATCH,
                format!(
                    "Header mismatch: MCP-Protocol-Version header '{h}' does not match _meta '{version}'"
                ),
                None,
            ));
        }
        Some(_) => {}
    }
    if !server.versions.contains(&version) {
        return Err(RpcError::bad_request(
            UNSUPPORTED_PROTOCOL_VERSION,
            "Unsupported protocol version",
            Some(json!({"supported": server.versions, "requested": version})),
        ));
    }
    if version == MODERN {
        check_mirrored_headers(headers, method, message)?;
    }
    Ok(RequestContext {
        version: Some(version.to_string()),
        client_capabilities: capabilities.clone(),
    })
}

/// 2026-07-28 mirrors `method` into `Mcp-Method`, and the tool, prompt or
/// resource into `Mcp-Name`. A missing or different header is refused, so
/// an intermediary routing on headers sees what the server runs.
fn check_mirrored_headers(
    headers: &HeaderMap,
    method: &str,
    message: &Value,
) -> Result<(), RpcError> {
    let mismatch = |text: String| Err(RpcError::bad_request(HEADER_MISMATCH, text, None));
    match header(headers, "mcp-method") {
        None => return mismatch("Header mismatch: Mcp-Method header is missing".into()),
        Some(h) if h != method => {
            return mismatch(format!(
                "Header mismatch: Mcp-Method header '{h}' does not match body value '{method}'"
            ));
        }
        Some(_) => {}
    }
    if !NAMED_METHODS.contains(&method) {
        return Ok(());
    }
    let field = if method == "resources/read" {
        "uri"
    } else {
        "name"
    };
    let body = message
        .pointer(&format!("/params/{field}"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    match header(headers, "mcp-name").map(decode_header_value) {
        None => mismatch("Header mismatch: Mcp-Name header is missing".into()),
        Some(None) => mismatch("Header mismatch: Mcp-Name header is not valid base64".into()),
        Some(Some(h)) if h != body => mismatch(format!(
            "Header mismatch: Mcp-Name header value '{h}' does not match body value '{body}'"
        )),
        Some(Some(_)) => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// Multi round-trip requests (SEP-2322)
// ---------------------------------------------------------------------------

/// One thing a server asks the client for inside an `InputRequiredResult`.
#[derive(Debug, Clone, PartialEq)]
pub struct InputRequest {
    method: &'static str,
    params: Value,
}

impl InputRequest {
    /// Ask the user to fill in a form (`elicitation/create`, form mode).
    pub fn elicit(message: &str, requested_schema: Value) -> Self {
        InputRequest {
            method: "elicitation/create",
            params: json!({"mode": "form", "message": message, "requestedSchema": requested_schema}),
        }
    }

    /// The client capability the request needs.
    fn capability(&self) -> &'static str {
        match self.method {
            "sampling/createMessage" => "sampling",
            "roots/list" => "roots",
            _ => "elicitation",
        }
    }
}

/// An `InputRequiredResult`: the client answers `requests` and retries the
/// original request with `inputResponses` and the `request_state` echoed.
/// Only `tools/call`, `prompts/get` and `resources/read` may return one.
///
/// Fails with `-32021` when the client did not declare a capability a
/// request needs, and with `-32602` for a legacy request, which has no way
/// to retry with input; the caller then falls back (for example, refuses).
pub fn input_required(
    ctx: &RequestContext,
    requests: Vec<(String, InputRequest)>,
    request_state: Option<String>,
) -> Result<Value, RpcError> {
    if !ctx.is_modern() {
        return Err(RpcError::new(
            INVALID_PARAMS,
            "this request needs input from the user, which needs MCP 2026-07-28",
        ));
    }
    let mut missing: Vec<&str> = requests
        .iter()
        .map(|(_, r)| r.capability())
        .filter(|c| !ctx.client_has(c))
        .collect();
    missing.sort_unstable();
    missing.dedup();
    if !missing.is_empty() {
        return Err(RpcError::missing_capability(&missing));
    }
    let mut result = json!({"resultType": "input_required"});
    if !requests.is_empty() {
        let map: Map<String, Value> = requests
            .into_iter()
            .map(|(key, r)| (key, json!({"method": r.method, "params": r.params})))
            .collect();
        result["inputRequests"] = Value::Object(map);
    }
    if let Some(state) = request_state {
        result["requestState"] = json!(state);
    }
    Ok(result)
}

/// What a retried request brings back: the client's answers and the
/// state the server sealed. Both are absent on a first attempt.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Retry {
    pub input_responses: Map<String, Value>,
    pub request_state: Option<String>,
}

/// Reads `inputResponses` and `requestState` from request params. Either
/// one in the wrong shape is a protocol error (`-32602`); unknown keys in
/// `inputResponses` are kept and left to the caller to ignore.
pub fn retry_of(params: &Value) -> Result<Retry, RpcError> {
    let input_responses = match params.get("inputResponses") {
        None => Map::new(),
        Some(Value::Object(map)) => {
            if let Some((key, _)) = map.iter().find(|(_, v)| !v.is_object()) {
                return Err(RpcError::new(
                    INVALID_PARAMS,
                    format!("Invalid params: inputResponses['{key}'] must be an object"),
                ));
            }
            map.clone()
        }
        Some(_) => {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "Invalid params: inputResponses must be an object",
            ));
        }
    };
    let request_state = match params.get("requestState") {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "Invalid params: requestState must be a string",
            ));
        }
    };
    Ok(Retry {
        input_responses,
        request_state,
    })
}

/// Reads a retried request's `inputResponses` and `requestState`, and
/// opens the state against `binding`. A request carrying state the server
/// did not seal for this caller and request is refused (`-32602`), so a
/// client cannot forge or replay it. Returns the retry and the state's
/// payload, if any.
pub fn verified_retry(
    signer: &StateSigner,
    binding: &StateBinding,
    params: &Value,
) -> Result<(Retry, Option<Value>), RpcError> {
    let retry = retry_of(params)?;
    let payload = match &retry.request_state {
        Some(state) => Some(signer.open(state, binding)?),
        None => None,
    };
    Ok((retry, payload))
}

/// A `tools/call` result from an app, made safe to pass on. The gateway
/// asks apps for a handshake revision, so a well-behaved app never sends
/// an interim result; one that does would leave the client retrying with
/// input the gateway cannot relay, so it becomes a tool error instead.
pub fn upstream_result(result: Value) -> Value {
    match result.get("resultType").and_then(Value::as_str) {
        Some(kind) if kind != "complete" => json!({
            "content": [{"type": "text", "text": format!(
                "the app answered with a '{kind}' result, which the gateway cannot pass on"
            )}],
            "isError": true
        }),
        _ => result,
    }
}

/// What a sealed `requestState` is bound to: who asked, and which request.
/// State presented by anyone else, or on any other request, is refused.
#[derive(Debug, Clone, PartialEq)]
pub struct StateBinding {
    pub principal: String,
    pub method: String,
    /// A digest of the request's salient parameters, for example the tool
    /// name and its arguments.
    pub request: String,
}

impl StateBinding {
    pub fn new(principal: &str, method: &str, salient: &Value) -> Self {
        let digest = Sha256::digest(salient.to_string().as_bytes());
        StateBinding {
            principal: principal.to_string(),
            method: method.to_string(),
            request: URL_SAFE_NO_PAD.encode(digest),
        }
    }
}

/// Seals and opens `requestState` with HMAC-SHA256, as SEP-2322 asks of
/// state that influences what a server does. The key is made at startup
/// and never leaves the process, so state does not survive a restart; a
/// client then gets a fresh `InputRequiredResult`.
pub struct StateSigner {
    key: [u8; 32],
}

impl Default for StateSigner {
    fn default() -> Self {
        use rand_core::{OsRng, RngCore};
        let mut key = [0u8; 32];
        OsRng.fill_bytes(&mut key);
        StateSigner { key }
    }
}

impl StateSigner {
    fn mac(&self, data: &[u8]) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC takes any key length");
        mac.update(data);
        mac
    }

    /// Seals `payload` for `binding`, valid for `ttl`.
    pub fn seal(&self, binding: &StateBinding, payload: &Value, ttl: Duration) -> String {
        let expires = now_secs() + ttl.as_secs();
        let body = json!({
            "p": binding.principal,
            "m": binding.method,
            "r": binding.request,
            "e": expires,
            "v": payload,
        })
        .to_string();
        let tag = self.mac(body.as_bytes()).finalize().into_bytes();
        format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(body),
            URL_SAFE_NO_PAD.encode(tag)
        )
    }

    /// Opens state sealed by [`StateSigner::seal`], returning its payload.
    /// Fails when the state was changed, has expired, or was sealed for
    /// another caller or request.
    pub fn open(&self, state: &str, binding: &StateBinding) -> Result<Value, RpcError> {
        let invalid = || RpcError::new(INVALID_PARAMS, "Invalid params: requestState is not valid");
        let (body, tag) = state.split_once('.').ok_or_else(invalid)?;
        let body = URL_SAFE_NO_PAD.decode(body).map_err(|_| invalid())?;
        let tag = URL_SAFE_NO_PAD.decode(tag).map_err(|_| invalid())?;
        self.mac(&body).verify_slice(&tag).map_err(|_| invalid())?;
        let sealed: Value = serde_json::from_slice(&body).map_err(|_| invalid())?;
        let expires = sealed.get("e").and_then(Value::as_u64).unwrap_or(0);
        if expires <= now_secs() {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "Invalid params: requestState has expired",
            ));
        }
        let bound = sealed.get("p").and_then(Value::as_str) == Some(binding.principal.as_str())
            && sealed.get("m").and_then(Value::as_str) == Some(binding.method.as_str())
            && sealed.get("r").and_then(Value::as_str) == Some(binding.request.as_str());
        if !bound {
            return Err(invalid());
        }
        Ok(sealed.get("v").cloned().unwrap_or(Value::Null))
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    const SERVER: Server = Server {
        name: "amoeba",
        title: None,
        versions: &[MODERN, "2025-11-25", "2025-06-18", "2025-03-26"],
    };

    fn meta(version: &str) -> Value {
        json!({PROTOCOL_VERSION_KEY: version, CLIENT_CAPABILITIES_KEY: {}})
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    fn modern_headers(method: &str) -> HeaderMap {
        headers(&[("mcp-protocol-version", MODERN), ("mcp-method", method)])
    }

    // @lat: [[gateway#MCP protocol revisions#Legacy and modern requests]]
    #[test]
    fn a_request_without_meta_is_legacy() {
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}});
        assert_eq!(
            negotiate(&SERVER, &HeaderMap::new(), &msg),
            Ok(RequestContext::legacy())
        );
        let later = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
        let h = headers(&[("mcp-protocol-version", "2025-11-25")]);
        assert_eq!(negotiate(&SERVER, &h, &later), Ok(RequestContext::legacy()));
        assert_eq!(SERVER.initialize_version(Some(MODERN)), "2025-11-25");
        assert_eq!(SERVER.initialize_version(Some("2025-06-18")), "2025-06-18");
    }

    // @lat: [[gateway#MCP protocol revisions#Request checks]]
    #[test]
    fn modern_requests_are_checked_in_spec_order() {
        let discover = |params: Value| json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": params});
        let h = modern_headers("server/discover");
        let code = |r: Result<RequestContext, RpcError>| {
            r.map(|_| 0).unwrap_or_else(|e| {
                assert_eq!(e.status, StatusCode::BAD_REQUEST);
                e.code
            })
        };

        assert_eq!(
            code(negotiate(&SERVER, &h, &discover(json!({})))),
            INVALID_PARAMS
        );
        assert_eq!(
            code(negotiate(
                &SERVER,
                &h,
                &discover(json!({"_meta": {CLIENT_CAPABILITIES_KEY: {}}}))
            )),
            INVALID_PARAMS
        );
        assert_eq!(
            code(negotiate(
                &SERVER,
                &h,
                &discover(json!({"_meta": {PROTOCOL_VERSION_KEY: MODERN}}))
            )),
            INVALID_PARAMS
        );
        assert_eq!(
            code(negotiate(
                &SERVER,
                &h,
                &discover(json!({"_meta": meta("v999")}))
            )),
            HEADER_MISMATCH
        );
        let v999 = headers(&[
            ("mcp-protocol-version", "v999"),
            ("mcp-method", "server/discover"),
        ]);
        let err = negotiate(&SERVER, &v999, &discover(json!({"_meta": meta("v999")}))).unwrap_err();
        assert_eq!(err.code, UNSUPPORTED_PROTOCOL_VERSION);
        assert_eq!(err.data.unwrap()["requested"], "v999");

        let no_method = headers(&[("mcp-protocol-version", MODERN)]);
        assert_eq!(
            code(negotiate(
                &SERVER,
                &no_method,
                &discover(json!({"_meta": meta(MODERN)}))
            )),
            HEADER_MISMATCH
        );
        let ok = negotiate(&SERVER, &h, &discover(json!({"_meta": meta(MODERN)}))).unwrap();
        assert!(ok.is_modern());
    }

    // @lat: [[gateway#MCP protocol revisions#Request checks]]
    #[test]
    fn mcp_name_must_match_the_tool_even_when_base64() {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "café", "arguments": {}, "_meta": meta(MODERN)}});
        let mut h = modern_headers("tools/call");
        assert_eq!(
            negotiate(&SERVER, &h, &call).unwrap_err().code,
            HEADER_MISMATCH
        );
        let encoded = format!("=?base64?{}?=", STANDARD.encode("café"));
        h.insert("mcp-name", HeaderValue::from_str(&encoded).unwrap());
        assert!(negotiate(&SERVER, &h, &call).is_ok());
        h.insert("mcp-name", HeaderValue::from_static("other"));
        assert_eq!(
            negotiate(&SERVER, &h, &call).unwrap_err().code,
            HEADER_MISMATCH
        );
    }

    // @lat: [[gateway#MCP protocol revisions#Results]]
    #[test]
    fn modern_results_carry_type_identity_and_cache_hints() {
        let ctx = RequestContext {
            version: Some(MODERN.into()),
            client_capabilities: json!({}),
        };
        let cache = Cache {
            ttl: Duration::from_secs(60),
            public: false,
        };
        let result = ctx.complete(&SERVER, json!({"tools": []}), Some(cache));
        assert_eq!(result["resultType"], "complete");
        assert_eq!(result["ttlMs"], 60_000);
        assert_eq!(result["cacheScope"], "private");
        assert_eq!(result["_meta"][SERVER_INFO_KEY]["name"], "amoeba");

        let legacy = RequestContext::legacy().complete(&SERVER, json!({"tools": []}), Some(cache));
        assert_eq!(legacy, json!({"tools": []}));
    }

    // @lat: [[gateway#MCP protocol revisions#Input required]]
    #[test]
    fn input_required_needs_the_declared_capability() {
        let mut ctx = RequestContext {
            version: Some(MODERN.into()),
            client_capabilities: json!({}),
        };
        let ask = || {
            vec![(
                "confirm".to_string(),
                InputRequest::elicit("Delete it?", json!({"type": "object"})),
            )]
        };
        let err = input_required(&ctx, ask(), None).unwrap_err();
        assert_eq!(err.code, MISSING_REQUIRED_CLIENT_CAPABILITY);
        assert_eq!(
            err.data.unwrap()["requiredCapabilities"],
            json!({"elicitation": {}})
        );

        ctx.client_capabilities = json!({"elicitation": {}});
        let result = input_required(&ctx, ask(), Some("s".into())).unwrap();
        assert_eq!(result["resultType"], "input_required");
        assert_eq!(
            result["inputRequests"]["confirm"]["method"],
            "elicitation/create"
        );
        assert_eq!(result["requestState"], "s");

        assert!(input_required(&RequestContext::legacy(), ask(), None).is_err());
    }

    // @lat: [[gateway#MCP protocol revisions#Input required]]
    #[test]
    fn retry_params_are_validated() {
        assert_eq!(retry_of(&json!({})), Ok(Retry::default()));
        assert!(retry_of(&json!({"inputResponses": null})).is_err());
        assert!(retry_of(&json!({"inputResponses": {"a": 12345}})).is_err());
        assert!(retry_of(&json!({"requestState": 1})).is_err());
        let retry = retry_of(&json!({"inputResponses": {"a": {"action": "accept"}, "extra": {}}, "requestState": "x"})).unwrap();
        assert_eq!(retry.input_responses.len(), 2);
        assert_eq!(retry.request_state.as_deref(), Some("x"));
    }

    // @lat: [[gateway#MCP protocol revisions#Sealed request state]]
    #[test]
    fn sealed_state_rejects_tampering_and_other_callers() {
        let signer = StateSigner::default();
        let binding = StateBinding::new("alice", "tools/call", &json!({"name": "drop"}));
        let state = signer.seal(&binding, &json!({"step": 2}), Duration::from_secs(60));
        assert_eq!(signer.open(&state, &binding), Ok(json!({"step": 2})));

        let mut tampered = state.clone();
        tampered.insert(0, 'x');
        assert!(signer.open(&tampered, &binding).is_err());
        assert!(signer.open("garbage", &binding).is_err());

        let bob = StateBinding::new("bob", "tools/call", &json!({"name": "drop"}));
        assert!(signer.open(&state, &bob).is_err());
        let other_call = StateBinding::new("alice", "tools/call", &json!({"name": "keep"}));
        assert!(signer.open(&state, &other_call).is_err());

        let expired = signer.seal(&binding, &json!(null), Duration::ZERO);
        assert!(signer.open(&expired, &binding).is_err());
        assert!(
            StateSigner::default().open(&state, &binding).is_err(),
            "another key"
        );
    }
}
