//! One MCP endpoint for every installed service.
//!
//! `POST /mcp` is a streamable-HTTP MCP server. `tools/list` shows the tools
//! of each installed MCP service the caller may use, plus one HTTP tool for
//! every other installed service. `tools/call` runs that tool through the
//! same proxy as `/v1/<service>/...`, so the token, role check, and
//! scale-to-zero wake still apply.

use crate::auth::Claims;
use crate::config::schema::{InterfaceType, ServiceConfig};
use crate::routing::operation::authorize;
use crate::routing::proxy::proxy_handler;
use crate::state::AppState;
use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, Method, Request, StatusCode, header::AUTHORIZATION},
    response::Response,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const CACHE_TTL: Duration = Duration::from_secs(60);
const PROTOCOL: &str = "2025-03-26";

struct ToolCache {
    fingerprint: String,
    at: Instant,
    tools: Vec<Value>,
    sessions: HashMap<String, String>,
}

fn cache() -> &'static Mutex<Option<ToolCache>> {
    static CACHE: OnceLock<Mutex<Option<ToolCache>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

/// Streamable HTTP entry. A valid bearer token is required by the route layer.
pub async fn mcp_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let claims =
        match crate::auth::middleware::verify_request_token(&state.jwt_engine, &headers).await {
            Ok(claims) => claims,
            Err(status) => return status_response(status),
        };
    let auth = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let request: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return rpc_error(None, -32700, "Parse error");
        }
    };
    let id = request.get("id").cloned();
    let method = request.get("method").and_then(|m| m.as_str()).unwrap_or("");
    // A notification has no id and expects no body.
    if id.is_none() {
        return Response::builder()
            .status(StatusCode::ACCEPTED)
            .body(Body::empty())
            .unwrap();
    }

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": protocol_of(&request),
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "amoeba", "version": env!("CARGO_PKG_VERSION") }
        })),
        "ping" => Ok(json!({})),
        "tools/list" => list_tools(state.clone(), &claims, &auth).await,
        "tools/call" => {
            let params = request.get("params").cloned().unwrap_or(json!({}));
            call_tool(state.clone(), &claims, &auth, &params).await
        }
        _ => Err((-32601, format!("Method not found: {method}"))),
    };

    match result {
        Ok(value) => rpc_ok(id, value),
        Err((code, message)) => rpc_error(id, code, &message),
    }
}

/// The spec allows GET only when the server streams messages of its own.
pub async fn mcp_get() -> Response {
    status_response(StatusCode::METHOD_NOT_ALLOWED)
}

pub async fn mcp_delete() -> Response {
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(Body::empty())
        .unwrap()
}

fn protocol_of(request: &Value) -> String {
    match request
        .pointer("/params/protocolVersion")
        .and_then(|v| v.as_str())
    {
        Some("2024-11-05" | "2025-03-26" | "2025-06-18") => request
            .pointer("/params/protocolVersion")
            .unwrap()
            .as_str()
            .unwrap()
            .to_string(),
        _ => PROTOCOL.to_string(),
    }
}

async fn list_tools(
    state: Arc<AppState>,
    claims: &Claims,
    auth: &str,
) -> Result<Value, (i32, String)> {
    let services = visible_services(&state, claims);
    let fingerprint = fingerprint(&services);
    if let Some(tools) = fresh_tools(&fingerprint) {
        return Ok(json!({ "tools": tools }));
    }

    let mut tools = vec![installed_services_tool()];
    let mut sessions = HashMap::new();
    for (name, cfg) in &services {
        if is_mcp(cfg) {
            match discover_mcp(state.clone(), auth, name, mcp_subpath(cfg)).await {
                Ok((session, found)) => {
                    if let Some(session) = session {
                        sessions.insert(name.clone(), session);
                    }
                    tools.extend(found);
                }
                Err(error) => tools.push(http_tool(name, cfg, Some(&error))),
            }
        } else {
            tools.push(http_tool(name, cfg, None));
        }
    }
    store_tools(&fingerprint, tools.clone(), sessions);
    Ok(json!({ "tools": tools }))
}

async fn call_tool(
    state: Arc<AppState>,
    claims: &Claims,
    auth: &str,
    params: &Value,
) -> Result<Value, (i32, String)> {
    let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
    let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
    if name == "installed_services" {
        let text =
            serde_json::to_string_pretty(&service_summaries(&state, claims)).unwrap_or_default();
        return Ok(tool_text(&text, false));
    }

    let Some((service, rest)) = split_tool(name) else {
        return Ok(tool_text(&format!("unknown tool '{name}'"), true));
    };
    let cfg = {
        let catalog = state.catalog.load();
        catalog.services.get(service).cloned()
    };
    let Some(cfg) = cfg else {
        return Ok(tool_text(
            &format!("service '{service}' is not installed"),
            true,
        ));
    };
    if !may_call(&cfg, claims, "add") && !cfg.public {
        return Ok(tool_text(&format!("not allowed to call '{service}'"), true));
    }

    if let Some(upstream_tool) = rest {
        mcp_call(state, auth, service, &cfg, upstream_tool, &arguments).await
    } else {
        http_call(state, auth, service, &arguments).await
    }
}

async fn mcp_call(
    state: Arc<AppState>,
    auth: &str,
    service: &str,
    cfg: &ServiceConfig,
    tool: &str,
    arguments: &Value,
) -> Result<Value, (i32, String)> {
    let subpath = mcp_subpath(cfg);
    let mut session = session_of(service);
    if session.is_none() {
        session = match open_session(state.clone(), auth, service, &subpath).await {
            Ok(id) => id,
            Err(error) => return Ok(tool_text(&error, true)),
        };
    }
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments }
    });
    let first = forward(
        state.clone(),
        auth,
        service,
        &subpath,
        "POST",
        &request,
        session.as_deref(),
    )
    .await;
    let reply = match first {
        Ok(reply) if reply.status.is_success() => reply,
        _ => {
            let session = match open_session(state.clone(), auth, service, &subpath).await {
                Ok(id) => id,
                Err(error) => return Ok(tool_text(&error, true)),
            };
            match forward(
                state,
                auth,
                service,
                &subpath,
                "POST",
                &request,
                session.as_deref(),
            )
            .await
            {
                Ok(reply) => reply,
                Err(error) => return Ok(tool_text(&error, true)),
            }
        }
    };
    if !reply.status.is_success() {
        return Ok(tool_text(
            &format!("{} {}", reply.status, String::from_utf8_lossy(&reply.body)),
            true,
        ));
    }
    let rpc = parse_rpc_body(&reply.content_type, &reply.body).unwrap_or(json!(null));
    if let Some(error) = rpc.get("error") {
        return Ok(tool_text(&error.to_string(), true));
    }
    Ok(rpc
        .get("result")
        .cloned()
        .unwrap_or_else(|| tool_text(&String::from_utf8_lossy(&reply.body), false)))
}

async fn http_call(
    state: Arc<AppState>,
    auth: &str,
    service: &str,
    arguments: &Value,
) -> Result<Value, (i32, String)> {
    let method = arguments
        .get("method")
        .and_then(|m| m.as_str())
        .unwrap_or("GET");
    let path = arguments
        .get("path")
        .and_then(|p| p.as_str())
        .unwrap_or("/");
    if method_of(method).is_none() {
        return Ok(tool_text(&format!("unsupported method '{method}'"), true));
    }
    let Some(subpath) = safe_subpath(path) else {
        return Ok(tool_text("path must stay inside the service", true));
    };
    let body = arguments.get("body").filter(|b| !b.is_null());
    let raw = body.map(|value| value.to_string());
    let reply = forward_raw(
        state,
        auth,
        service,
        &subpath,
        method,
        raw.as_deref().map(str::as_bytes),
    )
    .await;
    match reply {
        Ok(reply) => Ok(tool_text(
            &format!(
                "{} {}\n{}",
                reply.status,
                method,
                String::from_utf8_lossy(&reply.body)
            ),
            !reply.status.is_success(),
        )),
        Err(error) => Ok(tool_text(&error, true)),
    }
}

fn visible_services(state: &AppState, claims: &Claims) -> Vec<(String, ServiceConfig)> {
    let catalog = state.catalog.load();
    let mut services: Vec<_> = catalog
        .services
        .iter()
        .filter(|(_, cfg)| may_see(cfg, claims))
        .map(|(name, cfg)| (name.clone(), cfg.clone()))
        .collect();
    services.sort_by(|a, b| a.0.cmp(&b.0));
    services
}

fn service_summaries(state: &AppState, claims: &Claims) -> Vec<Value> {
    visible_services(state, claims)
        .into_iter()
        .map(|(name, cfg)| {
            json!({
                "name": name,
                "interface": cfg.interface.as_ref().map(|i| format!("{:?}", i.r#type)).unwrap_or_else(|| "http".into()),
                "path": cfg.interface.as_ref().and_then(|i| i.path.clone()),
                "summary": cfg.interface.as_ref().and_then(|i| i.summary.clone()),
            })
        })
        .collect()
}

fn may_see(service: &ServiceConfig, claims: &Claims) -> bool {
    service.public
        || ["read", "add", "update", "delete"]
            .iter()
            .any(|op| authorize(service, claims, op).is_ok())
}

fn may_call(service: &ServiceConfig, claims: &Claims, operation: &str) -> bool {
    service.public || authorize(service, claims, operation).is_ok()
}

fn is_mcp(cfg: &ServiceConfig) -> bool {
    cfg.interface
        .as_ref()
        .is_some_and(|iface| iface.r#type == InterfaceType::Mcp)
}

fn mcp_subpath(cfg: &ServiceConfig) -> String {
    cfg.interface
        .as_ref()
        .and_then(|iface| iface.path.as_deref())
        .map(trim_slashes)
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| "mcp".to_string())
}

fn trim_slashes(path: &str) -> String {
    path.trim_matches('/').to_string()
}

fn fingerprint(services: &[(String, ServiceConfig)]) -> String {
    services
        .iter()
        .map(|(name, cfg)| {
            let kind = if is_mcp(cfg) { "mcp" } else { "http" };
            format!("{name}:{kind}:{}", mcp_subpath(cfg))
        })
        .collect::<Vec<_>>()
        .join("|")
}

fn fresh_tools(fingerprint: &str) -> Option<Vec<Value>> {
    let guard = cache().lock().ok()?;
    let cached = guard.as_ref()?;
    (cached.fingerprint == fingerprint && cached.at.elapsed() < CACHE_TTL)
        .then(|| cached.tools.clone())
}

fn session_of(service: &str) -> Option<String> {
    cache().lock().ok().and_then(|guard| {
        guard
            .as_ref()
            .and_then(|c| c.sessions.get(service).cloned())
    })
}

fn store_tools(fingerprint: &str, tools: Vec<Value>, sessions: HashMap<String, String>) {
    if let Ok(mut guard) = cache().lock() {
        let previous = guard.take();
        let mut merged = sessions;
        if let Some(previous) = previous {
            for (name, session) in previous.sessions {
                merged.entry(name).or_insert(session);
            }
        }
        *guard = Some(ToolCache {
            fingerprint: fingerprint.to_string(),
            at: Instant::now(),
            tools,
            sessions: merged,
        });
    }
}

fn remember_session(service: &str, session: &str) {
    if let Ok(mut guard) = cache().lock()
        && let Some(cached) = guard.as_mut()
    {
        cached
            .sessions
            .insert(service.to_string(), session.to_string());
    }
}

async fn discover_mcp(
    state: Arc<AppState>,
    auth: &str,
    service: &str,
    subpath: String,
) -> Result<(Option<String>, Vec<Value>), String> {
    let session = open_session(state.clone(), auth, service, &subpath).await?;
    let request = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    });
    let reply = forward(
        state,
        auth,
        service,
        &subpath,
        "POST",
        &request,
        session.as_deref(),
    )
    .await?;
    if !reply.status.is_success() {
        return Err(format!(
            "{} {}",
            reply.status,
            String::from_utf8_lossy(&reply.body)
        ));
    }
    let rpc = parse_rpc_body(&reply.content_type, &reply.body)?;
    if let Some(error) = rpc.get("error") {
        return Err(error.to_string());
    }
    let found = rpc
        .pointer("/result/tools")
        .and_then(|tools| tools.as_array())
        .map(|tools| prefixed_tools(service, tools))
        .unwrap_or_default();
    if found.is_empty() {
        return Err("the service listed no tools".into());
    }
    Ok((session, found))
}

async fn open_session(
    state: Arc<AppState>,
    auth: &str,
    service: &str,
    subpath: &str,
) -> Result<Option<String>, String> {
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL,
            "capabilities": {},
            "clientInfo": { "name": "amoeba", "version": env!("CARGO_PKG_VERSION") }
        }
    });
    let reply = forward(
        state.clone(),
        auth,
        service,
        subpath,
        "POST",
        &request,
        None,
    )
    .await?;
    if !reply.status.is_success() {
        return Err(format!(
            "could not start an MCP session: {} {}",
            reply.status,
            String::from_utf8_lossy(&reply.body)
        ));
    }
    let session = reply.session;
    let note = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    let _ = forward(
        state,
        auth,
        service,
        subpath,
        "POST",
        &note,
        session.as_deref(),
    )
    .await;
    if let Some(session) = &session {
        remember_session(service, session);
    }
    Ok(session)
}

struct UpstreamReply {
    status: StatusCode,
    content_type: String,
    session: Option<String>,
    body: Vec<u8>,
}

async fn forward(
    state: Arc<AppState>,
    auth: &str,
    service: &str,
    subpath: &str,
    method: &str,
    body: &Value,
    session: Option<&str>,
) -> Result<UpstreamReply, String> {
    let bytes = serde_json::to_vec(body).map_err(|e| e.to_string())?;
    forward_raw_session(
        state,
        auth,
        service,
        subpath,
        method,
        Some(&bytes),
        session,
        true,
    )
    .await
}

async fn forward_raw(
    state: Arc<AppState>,
    auth: &str,
    service: &str,
    subpath: &str,
    method: &str,
    body: Option<&[u8]>,
) -> Result<UpstreamReply, String> {
    forward_raw_session(state, auth, service, subpath, method, body, None, false).await
}

async fn forward_raw_session(
    state: Arc<AppState>,
    auth: &str,
    service: &str,
    subpath: &str,
    method: &str,
    body: Option<&[u8]>,
    session: Option<&str>,
    mcp: bool,
) -> Result<UpstreamReply, String> {
    let method = method_of(method).ok_or_else(|| format!("unsupported method '{method}'"))?;
    let mut builder = Request::builder()
        .method(method)
        .uri(format!("/v1/{service}/{subpath}"))
        .header(AUTHORIZATION, auth);
    if mcp {
        builder = builder
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
    } else if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    if let Some(session) = session {
        builder = builder.header("mcp-session-id", session);
    }
    let request = builder
        .body(Body::from(body.unwrap_or_default().to_vec()))
        .map_err(|e| e.to_string())?;
    let response = proxy_handler(
        State(state),
        Path((service.to_string(), subpath.to_string())),
        None,
        request,
    )
    .await
    .map_err(|status| format!("gateway rejected the call with {status}"))?;
    read_reply(response).await
}

async fn read_reply(response: Response) -> Result<UpstreamReply, String> {
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let session = response
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = axum::body::to_bytes(response.into_body(), 10 * 1024 * 1024)
        .await
        .map_err(|e| e.to_string())?
        .to_vec();
    Ok(UpstreamReply {
        status,
        content_type,
        session,
        body,
    })
}

fn method_of(method: &str) -> Option<Method> {
    Method::from_bytes(method.to_ascii_uppercase().as_bytes()).ok()
}

/// A service-relative path: no scheme, no host, no `..`.
fn safe_subpath(path: &str) -> Option<String> {
    let path = path.trim();
    if path.contains("://") || path.starts_with("//") || path.split('/').any(|part| part == "..") {
        return None;
    }
    Some(trim_slashes(path))
}

fn installed_services_tool() -> Value {
    json!({
        "name": "installed_services",
        "description": "List the microservices installed on this Amoeba gateway that this token may use.",
        "inputSchema": { "type": "object", "properties": {} }
    })
}

fn http_tool(name: &str, cfg: &ServiceConfig, discovery_error: Option<&str>) -> Value {
    let summary = cfg
        .interface
        .as_ref()
        .and_then(|iface| iface.summary.clone())
        .unwrap_or_else(|| format!("Call the HTTP API of {name}."));
    let path = cfg
        .interface
        .as_ref()
        .and_then(|iface| iface.path.clone())
        .unwrap_or_else(|| "/".to_string());
    let description = match discovery_error {
        Some(error) => format!(
            "{summary} Tool discovery failed ({error}). Call its HTTP API instead; paths are relative to the service, for example {path}."
        ),
        None => format!("{summary} Paths are relative to the service, for example {path}."),
    };
    json!({
        "name": tool_name(name),
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": {
                "method": {
                    "type": "string",
                    "description": "HTTP method. Defaults to GET.",
                    "enum": ["GET", "POST", "PUT", "PATCH", "DELETE"]
                },
                "path": {
                    "type": "string",
                    "description": "Path under the service, starting with /."
                },
                "body": {
                    "description": "JSON request body for POST, PUT and PATCH."
                }
            },
            "required": ["path"]
        }
    })
}

/// Upstream MCP tools, named `<service>__<tool>` so one gateway list can hold them all.
fn prefixed_tools(service: &str, tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|tool| {
            let raw = tool.get("name")?.as_str()?;
            if raw.is_empty() {
                return None;
            }
            let mut exposed = tool.clone();
            exposed["name"] = json!(format!("{}__{}", tool_name(service), tool_name(raw)));
            let description = tool
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("");
            exposed["description"] = json!(format!("{service}: {description}"));
            if exposed.get("inputSchema").is_none() {
                exposed["inputSchema"] = json!({"type": "object", "properties": {}});
            }
            Some(exposed)
        })
        .collect()
}

fn tool_name(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() { "tool".into() } else { out }
}

/// `service__tool` is an upstream MCP tool. A name with no separator is the
/// service's own HTTP tool.
fn split_tool(name: &str) -> Option<(&str, Option<&str>)> {
    if name.is_empty() || name == "installed_services" {
        return None;
    }
    match name.split_once("__") {
        Some((service, tool)) if !service.is_empty() && !tool.is_empty() => {
            Some((service, Some(tool)))
        }
        Some(_) => None,
        None => Some((name, None)),
    }
}

fn parse_rpc_body(content_type: &str, body: &[u8]) -> Result<Value, String> {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("empty MCP response".into());
    }
    if content_type.contains("text/event-stream")
        || trimmed.starts_with("event:")
        || trimmed.contains("\ndata:")
    {
        let mut last = None;
        for line in trimmed.lines() {
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            if let Ok(value) = serde_json::from_str::<Value>(data.trim()) {
                last = Some(value);
            }
        }
        return last.ok_or_else(|| "MCP event stream had no JSON message".into());
    }
    serde_json::from_str(trimmed).map_err(|e| format!("MCP response was not JSON: {e}"))
}

fn tool_text(text: &str, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error
    })
}

fn rpc_ok(id: Option<Value>, result: Value) -> Response {
    json_response(
        StatusCode::OK,
        json!({"jsonrpc": "2.0", "id": id, "result": result}),
    )
}

fn rpc_error(id: Option<Value>, code: i32, message: &str) -> Response {
    json_response(
        StatusCode::OK,
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    )
}

fn status_response(status: StatusCode) -> Response {
    Response::builder()
        .status(status)
        .body(Body::empty())
        .unwrap()
}

fn json_response(status: StatusCode, value: Value) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(value.to_string()))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    // @lat: [[gateway#Installed-service MCP#Tool names]]
    #[test]
    fn prefixes_upstream_tools_and_splits_them_back() {
        let tools = prefixed_tools(
            "playwright-mcp",
            &[
                json!({"name": "browser_navigate", "description": "Open a URL", "inputSchema": {"type": "object"}}),
            ],
        );
        assert_eq!(tools[0]["name"], "playwright-mcp__browser_navigate");
        assert_eq!(
            split_tool("playwright-mcp__browser_navigate"),
            Some(("playwright-mcp", Some("browser_navigate")))
        );
        assert_eq!(split_tool("gotenberg"), Some(("gotenberg", None)));
        assert_eq!(split_tool("installed_services"), None);
    }

    // @lat: [[gateway#Installed-service MCP#Responses]]
    #[test]
    fn reads_json_and_sse_results() {
        let json_body = br#"{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}"#;
        let parsed = parse_rpc_body("application/json", json_body).unwrap();
        assert!(parsed.pointer("/result/tools").unwrap().is_array());

        let sse = b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[{\"name\":\"goto\"}]}}\n\n";
        let parsed = parse_rpc_body("text/event-stream", sse).unwrap();
        assert_eq!(parsed.pointer("/result/tools/0/name").unwrap(), "goto");
    }

    #[test]
    fn rejects_paths_that_leave_the_service() {
        assert_eq!(safe_subpath("/health"), Some("health".into()));
        assert_eq!(
            safe_subpath("forms/chromium/convert/url"),
            Some("forms/chromium/convert/url".into())
        );
        assert_eq!(safe_subpath("../etc/passwd"), None);
        assert_eq!(safe_subpath("http://example"), None);
    }
}
