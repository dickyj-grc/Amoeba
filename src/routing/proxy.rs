//! Extracts service_name/subpath from the incoming path and dispatches upstream.

use super::operation::{AccessDeny, authorize, resolve_operation};
use crate::apps::manager::not_ready_message;
use crate::apps::state::AppLifecycleState;
use crate::apps::tools;
use crate::auth::Claims;
use crate::auth::middleware::verify_request_token;
use crate::auth::{delegation, identity};
use crate::capacity::limiter::{fits_within_budget, sum_resource_usage};
use crate::config::schema::ServiceConfig;
use crate::lifecycle::address::{Held, Since};
use crate::lifecycle::container::{
    COLD_START_RETRY_AFTER_SECS, ColdStart, ServiceRuntimeState, begin_or_join_wake,
    cold_start_max_wait, is_occupying_capacity, now_unix, readiness_budget, wait_for_start,
};
use crate::lifecycle::driver::{self, configured_host, current_host};
use crate::metering::request_log::{self, WakeResult};
use crate::metering::telemetry::emit_usage_telemetry;
use crate::routing::{ratelimit, resource_metadata, websocket};
use crate::state::AppState;
use axum::{
    body::Body,
    extract::{ConnectInfo, Path, Request, State},
    http::{
        HeaderMap, HeaderName, HeaderValue, StatusCode, header::AUTHORIZATION, header::HOST,
        header::ORIGIN,
    },
    response::Response,
};
use futures_util::{FutureExt, StreamExt};
use std::net::SocketAddr;
use std::sync::{Arc, atomic::Ordering};
use std::time::Instant;
use tracing::{error, info, warn};

/// A request to an app whose start failed at least this long ago starts it
/// again. The pause keeps a broken app from being restarted on every call.
const RETRY_FAILED_APP_AFTER_SECS: u64 = 30;

/// Builds the upstream URL for a resolved service and request subpath.
pub fn build_target_url(host: &str, port: u16, subpath: &str) -> String {
    format!("http://{host}:{port}/{subpath}")
}

/// The caller's query string, if any, carried over to the app.
pub fn with_query(url: String, query: Option<&str>) -> String {
    match query {
        Some(query) if !query.is_empty() => format!("{url}?{query}"),
        _ => url,
    }
}

/// Header carrying *why* a request was rejected. `503` alone is ambiguous
/// between distinct fresh-activation failure modes (machine over capacity vs.
/// the driver failing to start the service vs. it never becoming ready) that
/// operators — and this module's own tests — need to tell apart.
const REJECTION_REASON_HEADER: &str = "x-amoeba-rejection-reason";

/// A rejection whose body explains it in plain text, for the console and
/// curl users; the header still carries the machine-readable reason.
fn rejection_with(status: StatusCode, reason: &'static str, detail: String) -> Response {
    Response::builder()
        .status(status)
        .header(REJECTION_REASON_HEADER, reason)
        .header("content-type", "text/plain; charset=utf-8")
        .body(Body::from(detail))
        .unwrap()
}

/// The rejection reason when an app the gateway thought was running did not
/// answer (stopped outside Amoeba); the next request starts it again.
pub const APP_RESTARTING: &str = "app-restarting";

/// The rejection reason for a cold start still running after
/// [`cold_start_max_wait`]. The hub turns it into a retryable JSON-RPC error.
pub const COLD_START_PENDING: &str = "cold-start-pending";

/// 503 with `Retry-After`: the app is starting and the same request will
/// work shortly.
fn retry_later(reason: &'static str, detail: String, retry_after_secs: u64) -> Response {
    let mut response = rejection_with(StatusCode::SERVICE_UNAVAILABLE, reason, detail);
    response.headers_mut().insert(
        axum::http::header::RETRY_AFTER,
        HeaderValue::from(retry_after_secs),
    );
    response
}

fn rejection(status: StatusCode, reason: &'static str) -> Response {
    Response::builder()
        .status(status)
        .header(REJECTION_REASON_HEADER, reason)
        .body(Body::empty())
        .unwrap()
}

/// Applies configured upstream credential injection (token translation) to an
/// outbound request. Fails closed: a configured credential that is missing,
/// empty, or unusable is an error, never an empty or absent header.
pub fn apply_upstream_auth(
    outbound_req: reqwest::RequestBuilder,
    service_cfg: &ServiceConfig,
) -> Result<reqwest::RequestBuilder, String> {
    let Some(auth_cfg) = &service_cfg.upstream_auth else {
        return Ok(outbound_req);
    };

    let token = || -> Result<String, String> {
        if let Some(secret_ref) = &auth_cfg.token_secret {
            let token = crate::lifecycle::driver::resolve_secret_ref(secret_ref)?;
            return if token.is_empty() {
                Err(format!("upstream token secret '{secret_ref}' is empty"))
            } else {
                Ok(token)
            };
        }
        let env_var = auth_cfg
            .token_env_var
            .as_deref()
            .ok_or("upstream_auth has no token_env_var or token_secret")?;
        match std::env::var(env_var) {
            Ok(token) if !token.is_empty() => Ok(token),
            _ => Err(format!(
                "upstream token env var '{env_var}' is unset or empty"
            )),
        }
    };

    let (name, value) = match auth_cfg.r#type.as_str() {
        "bearer_static" => (AUTHORIZATION, format!("Bearer {}", token()?)),
        "custom_header" => {
            let hdr = auth_cfg
                .header_name
                .as_deref()
                .ok_or("upstream_auth custom_header has no header_name")?;
            let name = HeaderName::from_bytes(hdr.as_bytes())
                .map_err(|e| format!("invalid upstream header name '{hdr}': {e}"))?;
            (name, token()?)
        }
        other => return Err(format!("unknown upstream_auth type '{other}'")),
    };
    let value = HeaderValue::from_str(&value)
        .map_err(|_| "upstream token is not a valid header value".to_string())?;
    Ok(outbound_req.header(name, value))
}

/// Headers the gateway itself owns. Client-supplied copies are dropped so a
/// caller cannot pick their own org or secret.
fn is_gateway_identity_header(name: &HeaderName) -> bool {
    let lower = name.as_str().to_ascii_lowercase();
    lower == "x-amoeba-org"
        || lower == "x-amoeba-user"
        || lower == delegation::CALLER_TOKEN_HEADER
        || lower == identity::IDENTITY_HEADER
        || lower == "x-amoeba-roles"
        || lower.starts_with("x-amoeba-secret-")
}

fn external_target(
    base: &str,
    path: &str,
    query: Option<&str>,
) -> Result<reqwest::Url, &'static str> {
    let mut url = crate::net::url_guard::check_url(base, &Default::default())
        .map_err(|_| "external-url-invalid")?;
    let segments = path.split('/').filter(|segment| !segment.is_empty());
    {
        let mut target = url
            .path_segments_mut()
            .map_err(|_| "external-url-invalid")?;
        target.pop_if_empty();
        for segment in segments {
            if matches!(segment, "." | "..")
                || segment.contains(['\\', '%'])
                || segment.chars().any(char::is_control)
            {
                return Err("external-path-invalid");
            }
            target.push(segment);
        }
    }
    url.set_query(query);
    Ok(url)
}

async fn external_request(
    upstream: &crate::config::schema::ExternalUpstream,
    service: &str,
    claims: Option<&Claims>,
    path: &str,
    method: axum::http::Method,
    query: Option<&str>,
    request: (&HeaderMap, &std::path::Path),
) -> Result<reqwest::RequestBuilder, (StatusCode, &'static str)> {
    use crate::net::url_guard::{Limits, pinned_client, resolve_public};
    use axum::http::header::{ACCEPT, CONTENT_TYPE};
    let (headers, secrets_dir) = request;
    let token = if upstream.credentials.is_empty() {
        None
    } else {
        let key = claims
            .and_then(|caller| upstream.secret_for_roles(&caller.roles))
            .ok_or((StatusCode::FORBIDDEN, "external-role-credential-required"))?;
        let secret = crate::lifecycle::driver::resolve_secret_ref_at(
            secrets_dir,
            &format!("{service}/{key}"),
        )
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or((
            StatusCode::SERVICE_UNAVAILABLE,
            "external-secret-unavailable",
        ))?;
        let mut header = HeaderValue::from_str(&format!("Bearer {secret}")).map_err(|_| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "external-secret-unavailable",
            )
        })?;
        header.set_sensitive(true);
        Some(header)
    };
    let url = external_target(&upstream.url, path, query)
        .map_err(|reason| (StatusCode::BAD_REQUEST, reason))?;
    let address = resolve_public(&url)
        .await
        .map_err(|_| (StatusCode::BAD_GATEWAY, "external-address-rejected"))?;
    let limits = Limits {
        timeout: std::time::Duration::from_secs(30),
        ..Default::default()
    };
    let client = pinned_client(url.host_str().unwrap_or_default(), address, &limits)
        .map_err(|_| (StatusCode::BAD_GATEWAY, "external-client-unavailable"))?;
    let mut outbound = client.request(method, url);
    for header in [ACCEPT, CONTENT_TYPE] {
        if let Some(value) = headers.get(&header) {
            outbound = outbound.header(header, value);
        }
    }
    if let Some(token) = token {
        outbound = outbound.header(AUTHORIZATION, token);
    }
    Ok(outbound)
}

/// Copies the client's headers. Skips hop-by-hop headers, HOST (reqwest sets
/// the upstream host), AUTHORIZATION (handled by upstream_auth injection) and
/// gateway identity headers. SSE/MCP clients need Accept, Mcp-Session-Id,
/// Last-Event-ID, etc. to reach the upstream. A `local_upstream` service is
/// called as a local client: no ORIGIN, and `Host: localhost:<port>`.
fn forward_client_headers(
    mut outbound_req: reqwest::RequestBuilder,
    headers: &HeaderMap,
    service_cfg: &ServiceConfig,
) -> reqwest::RequestBuilder {
    for (name, value) in headers {
        if !is_hop_by_hop(name)
            && name != HOST
            && name != AUTHORIZATION
            // Set from the request's record instead (request_log).
            && name.as_str() != request_log::REQUEST_ID_HEADER
            && !is_gateway_identity_header(name)
            && !(service_cfg.local_upstream && name == ORIGIN)
        {
            outbound_req = outbound_req.header(name, value);
        }
    }
    if service_cfg.local_upstream {
        outbound_req =
            outbound_req.header(HOST, format!("localhost:{}", service_cfg.placement.port));
    }
    outbound_req
}

fn apply_caller_identity(
    mut outbound_req: reqwest::RequestBuilder,
    claims: Option<&Claims>,
) -> reqwest::RequestBuilder {
    let Some(claims) = claims else {
        return outbound_req;
    };
    if let Some(org) = &claims.org_id {
        outbound_req = outbound_req.header("x-amoeba-org", org);
    }
    // Comma-separated, as on the token. Always sent so an empty value means
    // "no roles" rather than a missing header the upstream might misread.
    outbound_req
        .header("x-amoeba-user", &claims.sub)
        .header("x-amoeba-roles", claims.roles.join(","))
}

/// Whether a token may be used on `service`: tokens without an audience
/// (console, service and delegated tokens) as before; an OAuth access token
/// only when its audience is exactly this service's resource.
pub fn audience_matches(state: &AppState, claims: &Claims, service: &str) -> bool {
    match (&claims.resource, state.oauth.get()) {
        (None, _) => true,
        (Some(aud), Some(oauth)) => *aud == oauth.resource_for(service),
        (Some(_), None) => false,
    }
}

fn is_mcp_service(service: &ServiceConfig) -> bool {
    service
        .interface
        .as_ref()
        .is_some_and(|i| i.r#type == crate::config::schema::InterfaceType::Mcp)
}

/// Header name the proxy uses for a secret injected per request.
pub fn secret_header_name(key: &str) -> String {
    format!("x-amoeba-secret-{}", key.to_ascii_lowercase())
}

pub fn apply_proxy_secrets(
    mut outbound_req: reqwest::RequestBuilder,
    service_cfg: &ServiceConfig,
) -> Result<reqwest::RequestBuilder, String> {
    if service_cfg.header_from_secret.is_empty() {
        return Ok(outbound_req);
    }
    let resolved =
        crate::lifecycle::driver::resolve_proxy_secrets(&service_cfg.header_from_secret)?;
    for (key, value) in resolved {
        let name = HeaderName::from_bytes(secret_header_name(&key).as_bytes())
            .map_err(|e| format!("invalid secret header for '{key}': {e}"))?;
        let value = HeaderValue::from_str(&value)
            .map_err(|_| format!("secret '{key}' is not a valid header value"))?;
        outbound_req = outbound_req.header(name, value);
    }
    Ok(outbound_req)
}

/// RAII guard that increments `active_connections` on creation and decrements
/// on drop. Moved into the response body stream so the connection is counted
/// until the client finishes reading (or disconnects), not just until response
/// headers arrive. This makes scale-to-zero safe for streamed/SSE responses.
struct ConnGuard(Arc<ServiceRuntimeState>);

impl ConnGuard {
    fn acquire(runtime: Arc<ServiceRuntimeState>) -> Self {
        runtime.active_connections.fetch_add(1, Ordering::Relaxed);
        Self(runtime)
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.active_connections.fetch_sub(1, Ordering::Relaxed);
    }
}

/// An open WebSocket session: counted as an active connection while open, so
/// the reaper never stops the app under it, and it restarts the idle clock
/// when it closes.
struct WsSession(ConnGuard);

impl Drop for WsSession {
    fn drop(&mut self) {
        self.0.0.touch();
    }
}

/// Hop-by-hop headers that must not be blindly forwarded between client and
/// upstream. Dropping these prevents connection-management confusion (e.g.
/// `Transfer-Encoding: chunked` from upstream being misinterpreted by the
/// gateway) and avoids leaking proxy internals.
fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str().to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

/// Handles the bare `/v1/:service_name/` root (no path segments after the
/// trailing slash). axum/matchit's `*subpath` wildcard only matches a
/// *non-empty* capture, so `/v1/:service_name/*subpath` alone never matches
/// this request at all -- it needs its own route, delegating to the same
/// logic with an empty subpath.
pub async fn proxy_handler_root(
    state: State<Arc<AppState>>,
    Path(service_name): Path<String>,
    peer: Option<ConnectInfo<SocketAddr>>,
    req: Request,
) -> Result<Response, StatusCode> {
    proxy_handler(state, Path((service_name, String::new())), peer, req).await
}

/// Restricts an internal catalog request to the configured app; redirects are not followed.
#[derive(Clone, Copy)]
pub(crate) enum CatalogFetch {
    Read,
    Query,
}

/// Every call to an app, direct or from `/mcp` and the hub. Each call is
/// noted in the request's record ([`request_log`]); a refusal is told by its
/// `x-amoeba-rejection-reason`.
pub async fn proxy_handler(
    state: State<Arc<AppState>>,
    path: Path<(String, String)>,
    peer: Option<ConnectInfo<SocketAddr>>,
    req: Request,
) -> Result<Response, StatusCode> {
    request_log::begin_call();
    let result = proxy_request(state, path, peer, req).await;
    request_log::end_call(&result);
    result
}

async fn proxy_request(
    State(state): State<Arc<AppState>>,
    Path((service_name, subpath)): Path<(String, String)>,
    peer: Option<ConnectInfo<SocketAddr>>,
    mut req: Request,
) -> Result<Response, StatusCode> {
    let start_time = Instant::now();

    // 1. Resolve target service configuration. Cloned out of the ArcSwap guard
    // immediately: `arc_swap::Guard` must not be held across `.await` points
    // (its own docs warn this can stall a concurrent writer), and this handler
    // awaits several times further down (auth, driver boot, the proxied call
    // itself).
    let service_cfg: ServiceConfig = {
        let catalog = state.catalog.load();
        catalog
            .services
            .get(&service_name)
            .cloned()
            .ok_or(StatusCode::NOT_FOUND)?
    };
    let service_cfg = &service_cfg;
    request_log::note_service(&service_name);

    // 1.5. Fail fast if the app is known but not yet ready. This prevents the
    // first request from blocking on a slow or failing image pull.
    if let Some(app_state) = state
        .app_state(&service_name)
        .filter(|_| service_cfg.external.is_none())
    {
        if !app_state.is_ready() {
            // A start that failed may have failed for a passing reason (the
            // host lost its container network, a registry was down), so a
            // request after a pause starts the app again instead of failing
            // until the gateway restarts. This request still gets a 503.
            let last_error = app_state.snapshot().message.unwrap_or_default();
            let (reason, detail) = if app_state.claim_retry(RETRY_FAILED_APP_AFTER_SECS) {
                crate::apps::manager::spawn_readiness_probe(
                    state.clone(),
                    service_name.clone(),
                    "retry",
                );
                (
                    "app-not-ready",
                    format!(
                        "app '{service_name}' failed to start ({last_error}); starting it again, retry shortly"
                    ),
                )
            } else if app_state.is_error() {
                let message = app_state.snapshot().message.unwrap_or_default();
                (
                    "app-error",
                    format!("app '{service_name}' failed to start: {message}"),
                )
            } else {
                (
                    "app-not-ready",
                    format!("app '{service_name}' is still being prepared; retry shortly"),
                )
            };
            if reason == "app-not-ready" {
                return Ok(retry_later(reason, detail, COLD_START_RETRY_AFTER_SECS));
            }
            return Ok(rejection_with(
                StatusCode::SERVICE_UNAVAILABLE,
                reason,
                detail,
            ));
        }
    } else if service_cfg.external.is_none() {
        // Services that pre-date the lifecycle state map are treated as ready
        // so existing config-file services keep working without an explicit
        // install step. They will get a lifecycle entry on the next catalog
        // reload and be probed then.
        state.set_app_state(&service_name, Arc::new(AppLifecycleState::ready()));
    }

    // 2. Authenticate, unless this service opted out via "public": true
    // The tool hub calls apps through this handler with its caller already
    // verified (routing::hub); every check below still applies.
    let hub_caller = req
        .extensions()
        .get::<crate::routing::hub::HubCall>()
        .map(|h| h.0.clone());
    let claims: Option<Claims> = if service_cfg.public {
        None
    } else if let Some(caller) = hub_caller {
        Some(caller)
    } else {
        match verify_request_token(&state.jwt_engine, req.headers()).await {
            // An OAuth access token works only on the service in its `aud`.
            Ok(claims) if !audience_matches(&state, &claims, &service_name) => {
                info!(
                    user = %claims.sub,
                    service = %service_name,
                    audience = ?claims.resource,
                    "⛔ OAuth token is for another service (401)"
                );
                return Ok(resource_metadata::unauthorized(
                    &state.public_origin(req.headers()),
                    &service_name,
                    &subpath,
                    Some("invalid_token"),
                ));
            }
            Ok(claims) => Some(claims),
            // Points MCP clients at where to get a token (RFC 9728).
            Err(StatusCode::UNAUTHORIZED) => {
                return Ok(resource_metadata::unauthorized(
                    &state.public_origin(req.headers()),
                    &service_name,
                    &subpath,
                    None,
                ));
            }
            Err(status) => return Err(status),
        }
    };

    if let Some(claims) = &claims {
        request_log::note_caller(claims);
    }

    // 3. Classify Operation: the service's operation_rules (method + subpath),
    // else the HTTP-method mapping.
    let Some(operation) = resolve_operation(service_cfg, req.method().as_str(), &subpath) else {
        return Ok(rejection(
            StatusCode::FORBIDDEN,
            "invalid-operation-capture",
        ));
    };
    if matches!(
        req.extensions().get::<CatalogFetch>(),
        Some(CatalogFetch::Query)
    ) && operation != "catalog.read"
    {
        return Ok(rejection(
            StatusCode::FORBIDDEN,
            "catalog-query-rule-required",
        ));
    }
    request_log::note_operation(&operation);
    if let Some(bound) = req.extensions().get::<super::catalog_mcp::BoundCall>()
        && claims.as_ref().is_none_or(|claims| {
            !super::catalog_mcp::still_bound(
                &state,
                &service_name,
                service_cfg,
                claims,
                bound,
                &operation,
            )
        })
    {
        return Ok(rejection(
            StatusCode::FORBIDDEN,
            "catalog-tool-not-approved",
        ));
    }

    // 4. ACL Check. Public services skip this. Otherwise the service's access
    // form (tenant-unaware, single-tenant, or per-org maps) selects the role list.
    if let Some(claims) = &claims {
        if let Err(deny) = authorize(service_cfg, claims, &operation) {
            info!(
                user = %claims.sub,
                org = ?claims.org_id,
                service = %service_name,
                operation = %operation,
                ?deny,
                "⛔ Access denied (403 Forbidden)"
            );
            let reason = match deny {
                AccessDeny::Tenant => "tenant",
                AccessDeny::Role => "role",
            };
            return Ok(rejection(StatusCode::FORBIDDEN, reason));
        }
        // A token an app got to act for its caller works only on the
        // services that app declared in `calls`.
        if !delegation::allows(claims, &service_name) {
            info!(
                user = %claims.sub,
                via = ?claims.via,
                service = %service_name,
                "⛔ Delegated token used outside its services (403 Forbidden)"
            );
            return Ok(rejection(StatusCode::FORBIDDEN, "delegation"));
        }
    }
    // Per caller per service: the signed-in user, else the client address.
    let per_minute = service_cfg
        .rate_limit_per_minute
        .unwrap_or_else(ratelimit::default_per_minute);
    let caller_key = match &claims {
        Some(claims) => format!("user:{}", claims.sub),
        None => match ratelimit::client_address(peer.map(|p| p.0.ip()), req.headers()) {
            Some(address) => format!("ip:{address}"),
            None => "anonymous".to_string(),
        },
    };
    if let Err(retry_after) = state
        .limits
        .allow_request(&format!("{service_name}|{caller_key}"), per_minute)
    {
        let mut response = rejection_with(
            StatusCode::TOO_MANY_REQUESTS,
            "rate-limit",
            format!(
                "more than {per_minute} requests a minute to '{service_name}'; retry in {retry_after}s"
            ),
        );
        if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
            response
                .headers_mut()
                .insert(axum::http::header::RETRY_AFTER, value);
        }
        return Ok(response);
    }

    // MCP tool calls: each needs the roles of its `tool:<name>` (or `tool:*`)
    // entry too. The body is read here only for services that use tool rules
    // or pinned tools, and for MCP apps to note the tool names in the
    // request record; it is forwarded unchanged below.
    let mut early_body: Option<axum::body::Bytes> = None;
    let mut called_tools: Vec<String> = Vec::new();
    let inspects = tools::inspects_tool_calls(service_cfg);
    if req.method() == axum::http::Method::POST
        && !websocket::is_websocket_upgrade(req.headers())
        && (inspects || is_mcp_service(service_cfg))
    {
        let body = axum::body::to_bytes(std::mem::take(req.body_mut()), 10 * 1024 * 1024)
            .await
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        let names = tools::tool_calls(&body);
        request_log::note_tools(&names);
        if is_mcp_service(service_cfg) {
            request_log::note_mcp_call();
            if let Some(method) = tools::first_method(&body) {
                request_log::note_mcp_method(&method);
            }
        }
        if inspects {
            called_tools = names;
        }
        early_body = Some(body);
        if let Some(claims) = &claims {
            for tool in &called_tools {
                let Some(tool_op) = tools::tool_operation(service_cfg, tool) else {
                    continue;
                };
                if authorize(service_cfg, claims, &tool_op).is_err() {
                    info!(
                        user = %claims.sub,
                        service = %service_name,
                        tool = %tool,
                        "⛔ Tool call denied (403 Forbidden)"
                    );
                    return Ok(rejection_with(
                        StatusCode::FORBIDDEN,
                        "tool",
                        format!("your roles may not call the tool '{tool}' on '{service_name}'"),
                    ));
                }
            }
        }
    }

    // Flow guard: refuse a call that sends data out when this user's
    // session already read untrusted input and private data. What the call
    // reads is remembered after the app answers with success (below).
    // Confirm before write: a call the user confirmed through `/mcp` or the
    // hub (routing::confirm) skips the rule, and a tool marked `confirm`
    // runs only so. All of this happens before the app is woken below.
    let confirmed = req
        .extensions()
        .get::<crate::routing::confirm::Confirmed>()
        .is_some_and(|c| c.covers(&service_name, &called_tools));
    let mut flow_record: Option<(String, String, crate::config::schema::FlowFlags)> = None;
    if let Some(claims) = &claims
        && let Some((flags, tools)) =
            crate::routing::flow::call_flags(service_cfg, &subpath, &called_tools)
    {
        let target = if tools.is_empty() {
            service_name.clone()
        } else {
            format!("{service_name} {tools}")
        };
        let session = crate::routing::flow::session_key(claims.org_id.as_deref(), &claims.sub);
        if !confirmed {
            if let crate::routing::flow::Decision::Block(message) =
                state.flow.check(&session, &target, flags)
            {
                return Ok(rejection_with(
                    StatusCode::FORBIDDEN,
                    "flow-blocked",
                    message,
                ));
            }
            if flags.confirm {
                state.flow.log(crate::routing::flow::Event::new(
                    &session, &target, "blocked", "confirm",
                ));
                return Ok(rejection_with(
                    StatusCode::FORBIDDEN,
                    "confirmation-required",
                    format!(
                        "'{target}' needs the user to confirm each call, which only an MCP client can do: call it through /mcp or /mcp/hub with MCP 2026-07-28 and the elicitation capability."
                    ),
                ));
            }
        }
        flow_record = Some((session, target, flags));
    }

    // Who called, for the usage log: "alice", or "alice via scraper".
    let caller_label = match &claims {
        Some(Claims {
            sub,
            via: Some(via),
            ..
        }) => format!("{sub} via {via}"),
        Some(claims) => claims.sub.clone(),
        None => "anonymous".to_string(),
    };

    // 5. Track Runtime Activity & Connection Counter. `runtime` is an owned
    // `Arc` clone (independent of any guard), but resolving it and computing
    // sibling usage below still needs a short-lived, synchronous-only borrow
    // of `runtime_states`/`catalog` — scoped tightly so neither guard is ever
    // held across the `.await` points further down.
    let runtime = {
        let runtimes = state.runtime_states.load();
        runtimes
            .get(&service_name)
            .cloned()
            .unwrap_or_else(|| Arc::new(ServiceRuntimeState::new()))
    };

    let driver = state.drivers.load().get(&service_name).cloned();
    // An app whose address is not known is started, never called by name.
    let has_host = current_host(driver.as_deref(), &runtime, service_cfg).is_some();

    let now = now_unix();
    let previous_active = runtime.active_connections.load(Ordering::Relaxed);
    let previous_last_accessed = runtime.last_accessed_unix.load(Ordering::Relaxed);
    let previous_has_activated = runtime.has_activated.load(Ordering::Relaxed);

    let was_already_occupying = is_occupying_capacity(
        service_cfg.placement.cooldown_seconds,
        previous_has_activated,
        previous_active,
        previous_last_accessed,
        now,
    );
    // Decided before this request touches the service, and announced before
    // it does: a concurrent request that sees this one's touch (and so
    // counts the service as occupying) also sees the start it is about to
    // begin, and starts or joins it instead of forwarding to a workload that
    // may not be up yet.
    let needs_start = service_cfg.external.is_none()
        && (!was_already_occupying
            || !has_host
            || runtime.is_running() == Some(false)
            || runtime.start_in_flight()
            || runtime.start_pending());
    let pending_start = needs_start.then(|| runtime.announce_start());

    runtime.touch();
    // Acquire the connection guard first; every early-return path below simply
    // drops it, which decrements the counter automatically.
    let guard = ConnGuard::acquire(runtime.clone());

    // A fresh activation: 5.5 gate against the machine's declared capacity
    // budget, then (Container Boot Check) make sure the driver has actually
    // started the service and wait for it to accept connections, before ever
    // attempting to proxy to it. A workload the gateway stopped also needs a
    // start, even one that counts as occupying, such as an always-on service
    // restarted for a settings change.
    // A request that comes back while an earlier cold start still runs joins
    // that start.
    if needs_start {
        // Withdrawn when the cold start below ends, by any path.
        let _pending_start = pending_start;
        let capacity_rejected = {
            let catalog = state.catalog.load();
            let runtimes = state.runtime_states.load();

            match service_cfg.machine_name(&catalog).and_then(|machine_name| {
                catalog
                    .machines
                    .get(machine_name)
                    .map(|m| (machine_name, m))
            }) {
                Some((machine_name, machine)) => {
                    let want = service_cfg.resource_footprint();

                    let sibling_specs: Vec<_> = catalog
                        .services
                        .iter()
                        .filter(|(other_name, other_cfg)| {
                            *other_name != &service_name
                                && other_cfg.machine_name(&catalog) == Some(machine_name)
                        })
                        .filter_map(|(other_name, other_cfg)| {
                            let other_runtime = runtimes.get(other_name)?;
                            let occupying = is_occupying_capacity(
                                other_cfg.placement.cooldown_seconds,
                                other_runtime.has_activated.load(Ordering::Relaxed),
                                other_runtime.active_connections.load(Ordering::Relaxed),
                                other_runtime.last_accessed_unix.load(Ordering::Relaxed),
                                now,
                            );
                            occupying.then(|| other_cfg.resource_footprint())
                        })
                        .collect();

                    let used = sum_resource_usage(sibling_specs.iter());

                    if !fits_within_budget(&machine.budget(), &used, &want) {
                        info!(
                            service = %service_name,
                            machine = %machine_name,
                            "🚫 Rejecting request: machine at capacity"
                        );
                        true
                    } else {
                        false
                    }
                }
                None => false,
            }
        };

        if capacity_rejected {
            // The guard drops here, rolling back the connection counter.
            return Ok(rejection(
                StatusCode::SERVICE_UNAVAILABLE,
                "machine-capacity",
            ));
        }

        // The driver start and the readiness wait run as one shared start on
        // their own task: requests that arrive meanwhile wait on it, and it
        // finishes even if they all give up. No request waits longer than
        // `cold_start_max_wait()`; past that it gets a retryable 503, so a
        // tunnel or client deadline (OpenAI's tunnel: 120 s) is never hit.
        // Only the request that begins the start records it (wake,
        // driver start, readiness); requests that join it note its ID.
        let orgs: Vec<String> = crate::apps::manager::orgs_of(service_cfg)
            .into_iter()
            .map(str::to_string)
            .collect();
        let (start, wake) = begin_or_join_wake(&runtime, |op| {
            let driver = driver.clone();
            let runtime = runtime.clone();
            let service = service_name.clone();
            let cfg = service_cfg.clone();
            let budget = readiness_budget(service_cfg.placement.startup_timeout_seconds);
            let ledger = state.ledger.get().cloned();
            let op = op.to_string();
            let event = move |kind: &'static str, phase: &'static str| {
                let orgs: Vec<&str> = orgs.iter().map(String::as_str).collect();
                crate::ledger::LifecycleEvent::new(&service, &orgs, kind, phase)
                    .op(&op)
                    .cause("request")
            };
            let note = move |e: crate::ledger::LifecycleEvent| {
                crate::ledger::note_lifecycle(ledger.as_ref(), e)
            };
            note(event("app.wake", "requested").request(
                request_log::current_request_id(),
                claims.as_ref().and_then(|c| c.org_id.clone()),
            ));
            let service = service_name.clone();
            async move {
                let began = Instant::now();
                if let Some(driver) = &driver {
                    note(event("app.start", "requested"));
                    let starting = Instant::now();
                    let started = driver.ensure_started(&runtime).await;
                    note(match &started {
                        Ok(_) => event("app.start", "completed").took(starting.elapsed()),
                        Err(_) => event("app.start", "failed")
                            .reason("start_failed")
                            .took(starting.elapsed()),
                    });
                    match started {
                        // Only apple-container reports a host here (a fresh IP
                        // on every start, no stable DNS name) -- cache it for
                        // this and future (warm) requests. Docker's address is
                        // found by the readiness wait below.
                        Ok(Some(host)) => {
                            runtime.set_resolved_host(host);
                            runtime.mark_running();
                        }
                        Ok(None) => runtime.mark_running(),
                        Err(e) => {
                            error!(service = %service, "failed to start service: {e}");
                            note(
                                event("app.wake", "failed")
                                    .reason("start_failed")
                                    .took(began.elapsed()),
                            );
                            return ColdStart::StartFailed(e.to_string());
                        }
                    }
                }
                let waiting = Instant::now();
                let ready =
                    driver::wait_until_ready(driver.as_deref(), &runtime, &cfg, budget).await;
                if ready.is_some() {
                    note(event("app.ready", "completed").took(waiting.elapsed()));
                    note(event("app.wake", "completed").took(began.elapsed()));
                    ColdStart::Ready
                } else {
                    error!(service = %service, "service did not become ready in time");
                    note(
                        event("app.ready", "failed")
                            .reason("not_ready")
                            .took(waiting.elapsed()),
                    );
                    note(
                        event("app.wake", "failed")
                            .reason("not_ready")
                            .took(began.elapsed()),
                    );
                    ColdStart::NotReady
                }
            }
            .boxed()
        });
        request_log::note_wake_operation(&wake.operation_id, wake.joined);

        let waking = Instant::now();
        let started = wait_for_start(start, cold_start_max_wait()).await;
        let result = match &started {
            Some(ColdStart::Ready) => WakeResult::Ok,
            Some(ColdStart::StartFailed(_) | ColdStart::NotReady) => WakeResult::Failed,
            None => WakeResult::Pending,
        };
        request_log::note_wake(&service_name, waking, wake.joined, result);
        match started {
            Some(ColdStart::Ready) => {}
            Some(ColdStart::StartFailed(_)) => {
                return Ok(rejection(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "driver-start-failed",
                ));
            }
            Some(ColdStart::NotReady) => {
                return Ok(rejection_with(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "driver-not-ready",
                    not_ready_message(service_cfg.placement.port, &[]),
                ));
            }
            None => {
                info!(service = %service_name, "⏳ Cold start outlasted the wait cap; answering retry");
                return Ok(retry_later(
                    COLD_START_PENDING,
                    format!(
                        "'{service_name}' is still starting; retry in {COLD_START_RETRY_AFTER_SECS}s"
                    ),
                    COLD_START_RETRY_AFTER_SECS,
                ));
            }
        }
    }

    // 5.9. Pinned MCP tools: a tool that is new or changed since an admin
    // approved the list cannot be called. The list is read again after a
    // start and every few minutes.
    if !called_tools.is_empty() && service_cfg.tools.is_some() {
        match tools::unapproved(&state, &service_name, service_cfg, !was_already_occupying).await {
            Ok(pins) => {
                if let Some(tool) = called_tools.iter().find(|t| !tools::is_approved(&pins, t)) {
                    return Ok(rejection_with(
                        StatusCode::FORBIDDEN,
                        "tool-not-approved",
                        format!(
                            "the tool '{tool}' on '{service_name}' is new or changed since its tools were approved; an admin must approve the current list (POST /admin/apps/{service_name}/tools/approve)"
                        ),
                    ));
                }
            }
            Err(message) => {
                error!(service = %service_name, "cannot check the MCP tool list: {message}");
                return Ok(rejection_with(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "tool-check-failed",
                    format!("could not check the tools of '{service_name}': {message}"),
                ));
            }
        }
    }

    // 6. Build Upstream Request URL, from the address the last start found or,
    // where names cannot be confused, the configured name. No address means
    // the app stopped meanwhile.
    let host = if service_cfg.external.is_some() {
        None
    } else {
        match current_host(driver.as_deref(), &runtime, service_cfg) {
            Some(host) => Some(host),
            None => {
                return Ok(restart_on_retry(
                    &state,
                    &service_name,
                    service_cfg,
                    &runtime,
                    "its address is not known",
                ));
            }
        }
    };
    let mut outbound_req = if let Some(external) = &service_cfg.external {
        if websocket::is_websocket_upgrade(req.headers()) {
            return Ok(rejection(
                StatusCode::BAD_REQUEST,
                "external-websocket-disabled",
            ));
        }
        match external_request(
            external,
            &service_name,
            claims.as_ref(),
            &subpath,
            req.method().clone(),
            req.uri().query(),
            (req.headers(), &state.config_dir().join("secrets")),
        )
        .await
        {
            Ok(request) => request,
            Err((status, reason)) => return Ok(rejection(status, reason)),
        }
    } else {
        let host = host.as_deref().ok_or(StatusCode::BAD_GATEWAY)?;
        let catalog = req.extensions().get::<CatalogFetch>().is_some();
        let (client, url_host) = state
            .app_client(&runtime, service_cfg, host, catalog)
            .map_err(|message| {
                error!(service = %service_name, "{message}");
                StatusCode::BAD_GATEWAY
            })?;
        let target_url = with_query(
            build_target_url(&url_host, service_cfg.placement.port, &subpath),
            req.uri().query(),
        );
        client.request(req.method().clone(), &target_url)
    };

    if service_cfg.external.is_none() {
        // 6.5. Forward client headers before consuming the body.
        outbound_req = forward_client_headers(outbound_req, req.headers(), service_cfg);
        // The request's main ID, also on the calls `/mcp` and the hub make for
        // it. A caller's own `x-request-id` was dropped above and never reaches
        // the app as the ID.
        if let Some(id) = request_log::current_request_id() {
            outbound_req = outbound_req.header(request_log::REQUEST_ID_HEADER, id);
        }

        // The caller's org and user come from the verified token, never from
        // headers the client supplied (those were dropped above).
        outbound_req = apply_caller_identity(outbound_req, claims.as_ref());

        // The same facts, signed, for apps that must not trust plain headers.
        if let Some(claims) = &claims {
            match identity::issue(claims, &service_name) {
                Ok(token) => outbound_req = outbound_req.header(identity::IDENTITY_HEADER, token),
                Err(message) => error!(service = %service_name, "{message}"),
            }
        }

        // An app that calls other services for its caller gets a token to do so
        // as that caller, limited to the services it declared.
        if let Some(claims) = &claims
            && req.extensions().get::<CatalogFetch>().is_none()
            && !service_cfg.calls.is_empty()
        {
            match delegation::issue(claims, &service_name, &service_cfg.calls) {
                Ok(token) => {
                    outbound_req = outbound_req.header(delegation::CALLER_TOKEN_HEADER, token)
                }
                Err(message) => error!(service = %service_name, "{message}"),
            }
        }

        // 7. Handle Upstream Token Translation / Credential Injection
        outbound_req = match apply_upstream_auth(outbound_req, service_cfg)
            .and_then(|req| apply_proxy_secrets(req, service_cfg))
        {
            Ok(req) => req,
            Err(message) => {
                error!(service = %service_name, "{message}");
                return Ok(rejection(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "secret-unavailable",
                ));
            }
        };
    }

    // 7.5. A WebSocket handshake: hand the connection to the app instead of
    // proxying one request. Same checks and headers as any request.
    if websocket::is_websocket_upgrade(req.headers()) {
        let client = hyper::upgrade::on(&mut req);
        let upstream_req = outbound_req.build().map_err(|_| StatusCode::BAD_GATEWAY)?;
        let url = upstream_req.url();
        let path_and_query = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_string(),
        };
        let host = host.as_deref().ok_or(StatusCode::BAD_GATEWAY)?;
        let port = service_cfg.placement.port;
        let host_header = if service_cfg.local_upstream {
            format!("localhost:{port}")
        } else {
            let name = configured_host(service_cfg);
            format!("{}:{port}", name.as_deref().unwrap_or(host))
        };
        let still_there = async {
            match &driver {
                Some(driver) => driver.still_at(&runtime, host, Since::Now).await,
                None => Held::Yes,
            }
        };
        let session = WsSession(guard);
        let handshake = Instant::now();
        let result = websocket::tunnel(
            (host, port),
            &path_and_query,
            &host_header,
            upstream_req.headers(),
            still_there,
            client,
            session,
        )
        .await;
        request_log::note_upstream(handshake);
        return match result {
            Ok(response) => {
                request_log::note_forwarded();
                if let Some((session, target, flags)) = &flow_record {
                    state.flow.record(session, target, *flags);
                }
                emit_usage_telemetry(
                    &caller_label,
                    claims.as_ref().and_then(|c| c.org_id.as_deref()),
                    &service_name,
                    &operation,
                    response.status().as_u16(),
                    start_time.elapsed().as_millis(),
                );
                Ok(response)
            }
            Err(websocket::TunnelError::NotThere(why)) => Ok(restart_on_retry(
                &state,
                &service_name,
                service_cfg,
                &runtime,
                &why,
            )),
            Err(websocket::TunnelError::Unknown) => Ok(docker_is_silent(&service_name)),
            Err(websocket::TunnelError::Handshake(message)) => {
                error!(service = %service_name, "WebSocket handshake failed: {message}");
                Err(StatusCode::BAD_GATEWAY)
            }
        };
    }

    // Forward Request Payload Body
    let body_bytes = match early_body {
        Some(body) => body,
        None => axum::body::to_bytes(req.into_body(), 10 * 1024 * 1024)
            .await
            .map_err(|_| StatusCode::BAD_REQUEST)?,
    };

    outbound_req = outbound_req.body(body_bytes);

    // 7.9. The address may have gone to another app's container since the
    // start, or while the body came in, so ask right before sending.
    if let (Some(host), Some(driver)) = (&host, &driver) {
        match driver.still_at(&runtime, host, Since::Recently).await {
            Held::Yes => {}
            Held::No => {
                return Ok(restart_on_retry(
                    &state,
                    &service_name,
                    service_cfg,
                    &runtime,
                    "its container left its address",
                ));
            }
            Held::Unknown => return Ok(docker_is_silent(&service_name)),
        }
    }

    // 8. Execute Forward Proxy Request
    let sending = Instant::now();
    let response = outbound_req.send().await;
    request_log::note_upstream(sending);

    match response {
        Ok(res) => {
            request_log::note_forwarded();
            let status = res.status();
            if service_cfg.external.is_some() && status.is_redirection() {
                return Ok(rejection(
                    StatusCode::BAD_GATEWAY,
                    "external-redirect-refused",
                ));
            }
            if status.is_success()
                && let Some((session, target, flags)) = &flow_record
            {
                state.flow.record(session, target, *flags);
            }

            // 9. Emit Usage Telemetry Log (at response-headers time; body may
            // stream for minutes for SSE).
            emit_usage_telemetry(
                &caller_label,
                claims.as_ref().and_then(|c| c.org_id.as_deref()),
                &service_name,
                &operation,
                status.as_u16(),
                start_time.elapsed().as_millis(),
            );

            // Copy response headers before consuming the body.
            let response_headers: Vec<_> = res
                .headers()
                .iter()
                .filter(|(name, _)| {
                    !is_hop_by_hop(name)
                        && (service_cfg.external.is_none() || name.as_str() == "content-encoding")
                })
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect();
            let res_content_is_json = res
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(';').next())
                .is_some_and(|mime| {
                    mime.eq_ignore_ascii_case("application/json")
                        || mime.to_ascii_lowercase().ends_with("+json")
                });

            // 10. Stream the response body back to the client. The connection
            // guard is moved into the stream closure so `active_connections`
            // stays incremented until the client finishes reading or disconnects.
            // `touch()` on each chunk advances the idle clock, so the reaper only
            // scales down silent streams, not active ones.
            let rt = runtime.clone();
            // MCP apps: note task handles in the responses, so the reaper
            // keeps the app up while a task runs (lifecycle::tasks).
            let mut tap = if is_mcp_service(service_cfg) {
                crate::lifecycle::tasks::TaskTap::new(
                    state.tasks.clone(),
                    &service_name,
                    res.headers()
                        .get(axum::http::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok()),
                    res.content_length(),
                )
            } else {
                None
            };
            let stream = res.bytes_stream().inspect(move |chunk| {
                let _ = &guard; // hold the guard for the lifetime of the stream
                rt.touch();
                if let (Some(tap), Ok(bytes)) = (tap.as_mut(), chunk) {
                    tap.feed(bytes);
                }
            });
            let body = Body::from_stream(stream);

            let mut builder = Response::builder().status(status);
            if service_cfg.external.is_some() {
                // External responses share the gateway origin. Never serve
                // upstream HTML, scripts, redirects or cookies on that origin.
                let is_json = res_content_is_json;
                builder = builder
                    .header("content-security-policy", "sandbox")
                    .header("x-content-type-options", "nosniff")
                    .header("cache-control", "no-store")
                    .header(
                        "content-type",
                        if is_json {
                            "application/json"
                        } else {
                            "application/octet-stream"
                        },
                    );
                if !is_json {
                    builder = builder.header("content-disposition", "attachment");
                }
            }
            for (name, value) in response_headers {
                builder = builder.header(name, value);
            }
            builder
                .body(body)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
        }
        // Nothing answered at the app's address: its container was stopped
        // or removed outside Amoeba while the gateway thought it was up.
        // Mark it stopped so the next request starts it again, instead of
        // 502s until the idle timer runs out.
        Err(e)
            if e.is_connect()
                && (service_cfg.container.is_some() || service_cfg.stack_spec.is_some()) =>
        {
            Ok(restart_on_retry(
                &state,
                &service_name,
                service_cfg,
                &runtime,
                &e.to_string(),
            ))
        }
        Err(_) => Err(StatusCode::BAD_GATEWAY),
    }
}

/// Docker does not say whether the app still has its address, which on the
/// shared network may be another's by now. The app itself may be fine, so it
/// is not marked stopped.
fn docker_is_silent(service_name: &str) -> Response {
    retry_later(
        APP_RESTARTING,
        format!("Docker did not say where app '{service_name}' is; retry shortly"),
        1,
    )
}

/// The app is not where the gateway last found it: marks it stopped, so the
/// next request starts it and finds its address again, and answers 503.
fn restart_on_retry(
    state: &AppState,
    service_name: &str,
    service_cfg: &ServiceConfig,
    runtime: &ServiceRuntimeState,
    why: &str,
) -> Response {
    warn!(service = %service_name, "app did not answer ({why}); starting it again on the next request");
    runtime.mark_stopped();
    let orgs = crate::apps::manager::orgs_of(service_cfg);
    crate::ledger::note_lifecycle(
        state.ledger.get(),
        crate::ledger::LifecycleEvent::new(service_name, &orgs, "app.observed_down", "observed")
            .reason("connect_failed"),
    );
    retry_later(
        APP_RESTARTING,
        format!(
            "app '{service_name}' was not running; it starts again on the next request, retry shortly"
        ),
        1,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_target_keeps_base_authority_and_refuses_ambiguous_segments() {
        let url = external_target(
            "https://api.example.com:8443/v2/",
            "records/asset 1",
            Some("limit=2"),
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "https://api.example.com:8443/v2/records/asset%201?limit=2"
        );
        assert!(external_target("https://api.example.com/v2", "records/../admin", None).is_err());
        assert!(external_target("https://api.example.com/v2", "records/%2e", None).is_err());
    }
    // @lat: [[access-catalog#Per-role upstream credentials#Credential selection and header isolation]]
    #[tokio::test]
    async fn external_request_injects_only_the_selected_role_credential() {
        let secrets = tempfile::tempdir().unwrap();
        let service_secrets = secrets.path().join("fixture");
        std::fs::create_dir(&service_secrets).unwrap();
        std::fs::write(service_secrets.join("WRITER"), "synthetic-writer").unwrap();
        std::fs::write(service_secrets.join("READER"), "synthetic-reader").unwrap();
        let upstream = serde_json::from_value(serde_json::json!({
            "url": "https://8.8.8.8/api",
            "credentials": [
                {"role":"writer","secret":"WRITER"},
                {"role":"reader","secret":"READER"}
            ]
        }))
        .unwrap();
        let claims = Claims {
            roles: vec!["reader".into(), "writer".into()],
            ..Default::default()
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Bearer caller-fixture"),
        );
        headers.insert("x-amoeba-user", HeaderValue::from_static("caller-fixture"));
        headers.insert("x-request-id", HeaderValue::from_static("caller-fixture"));
        headers.insert("cookie", HeaderValue::from_static("caller-fixture"));
        headers.insert("accept", HeaderValue::from_static("application/json"));

        // Build the request but do not send it. A literal public IP requires no DNS.
        let request = external_request(
            &upstream,
            "fixture",
            Some(&claims),
            "records",
            axum::http::Method::GET,
            Some("limit=2"),
            (&headers, secrets.path()),
        )
        .await
        .unwrap()
        .build()
        .unwrap();
        assert_eq!(
            request.url().as_str(),
            "https://8.8.8.8/api/records?limit=2"
        );
        assert_eq!(request.headers()[AUTHORIZATION], "Bearer synthetic-writer");
        assert!(request.headers()[AUTHORIZATION].is_sensitive());
        assert_eq!(request.headers()["accept"], "application/json");
        for header in ["cookie", "x-amoeba-user", "x-request-id"] {
            assert!(!request.headers().contains_key(header));
        }
    }
    use crate::config::schema::{ContainerSpec, Placement, UpstreamAuth};
    use std::collections::HashMap;

    fn base_service_cfg(upstream_auth: Option<UpstreamAuth>) -> ServiceConfig {
        ServiceConfig {
            external: None,
            placement: Placement {
                r#type: "vm".into(),
                ip: Some("127.0.0.1".into()),
                primary_service: None,
                port: 8080,
                cooldown_seconds: None,
                startup_timeout_seconds: None,
                machine: None,
            },
            container: Some(ContainerSpec {
                image: "img".into(),
                runtime: None,
                resources: None,
                env: HashMap::new(),
                command: Vec::new(),
            }),
            stack_spec: None,
            operation_rules: None,
            catalog: None,
            permissions: HashMap::new(),
            tenant: None,
            tenant_permissions: None,
            upstream_auth,
            public: false,
            env_from_secret: HashMap::new(),
            header_from_secret: HashMap::new(),
            local_upstream: false,
            interface: None,
            calls: Vec::new(),
            sandbox: None,
            rate_limit_per_minute: None,
            tools: None,
            source: None,
            overrides: None,
            flow: None,
            deployed_by: None,
            files: Vec::new(),
            data: Vec::new(),
        }
    }

    // @lat: [[gateway#Local upstreams]]
    #[test]
    fn local_upstream_drops_origin_and_sends_localhost_host() {
        let mut headers = HeaderMap::new();
        headers.insert(ORIGIN, HeaderValue::from_static("http://localhost:3064"));
        headers.insert(HOST, HeaderValue::from_static("gateway.example"));
        headers.insert("mcp-session-id", HeaderValue::from_static("s1"));
        let client = reqwest::Client::new();

        let mut cfg = base_service_cfg(None);
        let built = forward_client_headers(client.post("http://10.0.0.5:8080/mcp"), &headers, &cfg)
            .build()
            .unwrap();
        assert_eq!(
            built.headers().get(ORIGIN).unwrap(),
            "http://localhost:3064"
        );
        assert!(
            built.headers().get(HOST).is_none(),
            "reqwest sets Host itself"
        );

        cfg.local_upstream = true;
        let built = forward_client_headers(client.post("http://10.0.0.5:8080/mcp"), &headers, &cfg)
            .build()
            .unwrap();
        assert!(built.headers().get(ORIGIN).is_none());
        assert_eq!(built.headers().get(HOST).unwrap(), "localhost:8080");
        assert_eq!(built.headers().get("mcp-session-id").unwrap(), "s1");
    }

    // @lat: [[gateway#Caller identity]]
    #[test]
    fn caller_identity_comes_from_the_token() {
        let claims = crate::auth::Claims {
            sub: "analyst_user".into(),
            org_id: Some("org_client_alpha".into()),
            roles: vec!["analyst".into()],
            exp: 0,
            jti: "jti".into(),
            ..Default::default()
        };
        let client = reqwest::Client::new();
        let req = apply_caller_identity(client.get("http://127.0.0.1/x"), Some(&claims));
        let built = req.build().unwrap();
        assert_eq!(
            built.headers().get("x-amoeba-org").unwrap(),
            "org_client_alpha"
        );
        assert_eq!(
            built.headers().get("x-amoeba-user").unwrap(),
            "analyst_user"
        );
        assert_eq!(built.headers().get("x-amoeba-roles").unwrap(), "analyst");
        assert!(is_gateway_identity_header(&HeaderName::from_static(
            "x-amoeba-org"
        )));
        assert!(is_gateway_identity_header(&HeaderName::from_static(
            "x-amoeba-roles"
        )));
        assert!(is_gateway_identity_header(&HeaderName::from_static(
            "x-amoeba-secret-api_key"
        )));
    }

    #[test]
    fn builds_upstream_target_url() {
        assert_eq!(
            build_target_url("gemma4", 11434, "v1/chat/completions"),
            "http://gemma4:11434/v1/chat/completions"
        );
    }

    #[test]
    fn leaves_request_untouched_without_upstream_auth() {
        let cfg = base_service_cfg(None);
        let client = reqwest::Client::new();
        let req = apply_upstream_auth(client.get("http://127.0.0.1:8080/x"), &cfg).unwrap();
        let built = req.build().unwrap();
        assert!(built.headers().get(AUTHORIZATION).is_none());
    }

    #[test]
    fn injects_bearer_static_upstream_auth() {
        unsafe { std::env::set_var("AMOEBA_TEST_UPSTREAM_TOKEN", "secret-token") };
        let cfg = base_service_cfg(Some(UpstreamAuth {
            r#type: "bearer_static".into(),
            token_env_var: Some("AMOEBA_TEST_UPSTREAM_TOKEN".into()),
            header_name: None,
            token_secret: None,
        }));

        let client = reqwest::Client::new();
        let req = apply_upstream_auth(client.get("http://127.0.0.1:8080/x"), &cfg).unwrap();
        let built = req.build().unwrap();

        assert_eq!(
            built.headers().get(AUTHORIZATION).unwrap(),
            "Bearer secret-token"
        );
    }

    #[test]
    fn injects_custom_header_upstream_auth() {
        unsafe { std::env::set_var("AMOEBA_TEST_UPSTREAM_HEADER_TOKEN", "internal-key") };
        let cfg = base_service_cfg(Some(UpstreamAuth {
            r#type: "custom_header".into(),
            token_env_var: Some("AMOEBA_TEST_UPSTREAM_HEADER_TOKEN".into()),
            header_name: Some("X-Internal-Key".into()),
            token_secret: None,
        }));

        let client = reqwest::Client::new();
        let req = apply_upstream_auth(client.get("http://127.0.0.1:8080/x"), &cfg).unwrap();
        let built = req.build().unwrap();

        assert_eq!(
            built.headers().get("X-Internal-Key").unwrap(),
            "internal-key"
        );
    }

    #[test]
    fn upstream_auth_reads_token_from_an_installed_secret() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("mcp")).unwrap();
        std::fs::write(dir.path().join("mcp/TOKEN"), "from-secret\n").unwrap();
        unsafe { std::env::set_var("AMOEBA_SECRETS_DIR", dir.path()) };
        let auth = |secret: &str| {
            base_service_cfg(Some(UpstreamAuth {
                r#type: "bearer_static".into(),
                token_env_var: Some("AMOEBA_TEST_UPSTREAM_TOKEN".into()),
                header_name: None,
                token_secret: Some(secret.into()),
            }))
        };
        let client = reqwest::Client::new();

        // The secret wins over token_env_var.
        let built = apply_upstream_auth(client.get("http://127.0.0.1/x"), &auth("mcp/TOKEN"))
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            built.headers().get(AUTHORIZATION).unwrap(),
            "Bearer from-secret"
        );
        // A missing secret file fails closed.
        assert!(apply_upstream_auth(client.get("http://127.0.0.1/x"), &auth("mcp/NOPE")).is_err());
    }

    // @lat: [[gateway#Upstream credentials#Fails closed]]
    #[test]
    fn upstream_auth_fails_closed_without_a_token() {
        let client = reqwest::Client::new();
        let auth = |r#type: &str, env: Option<&str>, header: Option<&str>| {
            base_service_cfg(Some(UpstreamAuth {
                r#type: r#type.into(),
                token_env_var: env.map(str::to_string),
                header_name: header.map(str::to_string),
                token_secret: None,
            }))
        };
        unsafe { std::env::remove_var("AMOEBA_TEST_UNSET_TOKEN") };
        unsafe { std::env::set_var("AMOEBA_TEST_EMPTY_TOKEN", "") };
        for cfg in [
            auth("bearer_static", Some("AMOEBA_TEST_UNSET_TOKEN"), None),
            auth("bearer_static", Some("AMOEBA_TEST_EMPTY_TOKEN"), None),
            auth("bearer_static", None, None),
            auth(
                "custom_header",
                Some("AMOEBA_TEST_UNSET_TOKEN"),
                Some("X-Key"),
            ),
            auth("custom_header", Some("AMOEBA_TEST_EMPTY_TOKEN"), None),
            auth("oauth_magic", Some("AMOEBA_TEST_EMPTY_TOKEN"), None),
        ] {
            assert!(apply_upstream_auth(client.get("http://127.0.0.1:8080/x"), &cfg).is_err());
        }
    }
}
