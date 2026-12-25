//! Approved Access Catalog actions exposed by the existing MCP entry points.

use super::{confirm, hub::HubCall, mcp_protocol::RpcError, operation, proxy};
use crate::{
    apps::{
        hub::IndexedTool,
        tools::{fingerprint, is_approved},
    },
    auth::{Claims, delegation},
    config::{
        access_catalog::{CatalogResource, CatalogSource},
        schema::{InterfaceType, ServiceConfig},
    },
    state::AppState,
};
use axum::{
    body::{Body, to_bytes},
    extract::{Path, State},
    http::Request,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Binding {
    operation: String,
    method: String,
    path: String,
    source_fingerprint: String,
}

impl Binding {
    /// The skill a `skill.<name>.read` action on `GET skills/<name>` reads:
    /// the action amoeba-skills publishes for each live skill
    /// ([`crate::routing::skills_mcp`]).
    pub(crate) fn skill_name(&self) -> Option<&str> {
        let name = self
            .operation
            .strip_prefix("skill.")?
            .strip_suffix(".read")?;
        (self.method == "GET" && self.path == format!("skills/{name}") && identifier(name))
            .then_some(name)
    }
}

#[derive(Clone)]
pub(crate) struct BoundCall {
    pub(crate) name: String,
    pub(crate) fingerprint: String,
}

pub(crate) fn uses_catalog(cfg: &ServiceConfig) -> bool {
    cfg.catalog.is_some()
        && !cfg
            .interface
            .as_ref()
            .is_some_and(|interface| interface.r#type == InterfaceType::Mcp)
}

fn source_fingerprint(source: &CatalogSource) -> String {
    fingerprint(&serde_json::to_value(source).expect("catalog sources serialize"))
}

pub(crate) fn revision(tools: &[IndexedTool]) -> String {
    fingerprint(&json!(
        tools
            .iter()
            .map(|tool| &tool.fingerprint)
            .collect::<Vec<_>>()
    ))
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

fn parameter(segment: &str) -> Option<&str> {
    segment
        .strip_prefix('{')?
        .strip_suffix('}')
        .filter(|name| identifier(name))
}

fn tool_id(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The tools an admin reviews and approves: definitions for every suggestion
/// except those `catalog_diagnostics` refuses. The catalog read and the
/// approval both use this, so the revision one shows is the one the other checks.
pub(crate) fn eligible_definitions(
    source: &CatalogSource,
    resources: &[CatalogResource],
) -> Vec<IndexedTool> {
    use crate::config::access_catalog::{catalog_diagnostics, without_invalid};
    definitions(
        source,
        &without_invalid(resources, &catalog_diagnostics(resources)),
    )
}

pub(crate) fn definitions(
    source: &CatalogSource,
    resources: &[CatalogResource],
) -> Vec<IndexedTool> {
    let source_fingerprint = source_fingerprint(source);
    let mut tools = BTreeMap::new();
    for resource in resources {
        for action in &resource.actions {
            let Some(matcher) = &action.matcher else {
                continue;
            };
            let [method] = matcher.methods.as_slice() else {
                continue;
            };
            let method = method.to_ascii_uppercase();
            if !matches!(
                method.as_str(),
                "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE"
            ) {
                continue;
            }
            let path = matcher.path.trim_matches('/');
            let mut path_fields = BTreeMap::new();
            if !path.split('/').all(|segment| {
                if let Some(key) = parameter(segment) {
                    path_fields.insert(key, json!({"type":"string"}));
                    true
                } else {
                    identifier(segment)
                }
            }) {
                continue;
            }
            let mut properties = serde_json::Map::new();
            let mut required = Vec::new();
            if !path_fields.is_empty() {
                let keys: Vec<&str> = path_fields.keys().copied().collect();
                properties.insert(
                    "path".into(),
                    json!({"type":"object","properties":path_fields,
                    "required":keys,"additionalProperties":false}),
                );
                required.push("path");
            }
            let payload = if matches!(method.as_str(), "GET" | "HEAD") {
                "query"
            } else {
                "body"
            };
            let input = action.input.clone().unwrap_or(json!({"type":"object"}));
            properties.insert(payload.into(), input);
            let name = format!("{}_{}", tool_id(&resource.id), tool_id(&action.id));
            if name.len() > 96 {
                continue;
            }
            let binding = Binding {
                operation: action.operation.clone(),
                method,
                path: path.into(),
                source_fingerprint: source_fingerprint.clone(),
            };
            let published = json!({"name":name,"description":action.description,
                "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false},
                "binding":binding});
            let mut indexed =
                IndexedTool::from_definition(&published).expect("catalog tools are named");
            indexed.catalog = Some(binding);
            // Sanitised names may collide. Expose neither competing action.
            tools
                .entry(name)
                .and_modify(|tool| *tool = None)
                .or_insert(Some(indexed));
        }
    }
    tools.into_values().flatten().collect()
}

pub(crate) fn may_call(
    service: &str,
    cfg: &ServiceConfig,
    claims: &Claims,
    tool: &IndexedTool,
) -> bool {
    let Some(binding) = &tool.catalog else {
        return false;
    };
    let Some(source) = &cfg.catalog else {
        return false;
    };
    uses_catalog(cfg)
        && !service.contains("__")
        && !cfg.public
        && delegation::allows(claims, service)
        && cfg.external.as_ref().is_none_or(|external| {
            external.credentials.is_empty() || external.secret_for_roles(&claims.roles).is_some()
        })
        && binding.source_fingerprint == source_fingerprint(source)
        && cfg.tools.as_ref().is_some_and(|pins| {
            is_approved(pins, &tool.name)
                && pins.approved.get(&tool.name) == Some(&tool.fingerprint)
        })
        && operation::authorize(cfg, claims, &binding.operation).is_ok()
}

pub(crate) fn list(
    state: &AppState,
    service: &str,
    cfg: &ServiceConfig,
    claims: &Claims,
) -> Vec<Value> {
    state
        .tool_index
        .service_tools(service)
        .into_iter()
        .filter(|tool| may_call(service, cfg, claims, tool))
        .map(|tool| {
            json!({"name":format!("{service}__{}",tool.name),
            "description":tool.description,"inputSchema":tool.input_schema})
        })
        .collect()
}

fn build_arguments(
    binding: &Binding,
    arguments: &Value,
) -> Option<(String, String, Option<String>)> {
    let args = arguments.as_object()?;
    let fields = args.get("path").and_then(Value::as_object);
    let mut subpath = Vec::new();
    for segment in binding.path.split('/') {
        let value = match parameter(segment) {
            Some(key) => fields?.get(key)?.as_str()?,
            None => segment,
        };
        if !identifier(value) {
            return None;
        }
        subpath.push(value);
    }
    let subpath = subpath.join("/");
    let mut uri = format!("/{subpath}");
    if matches!(binding.method.as_str(), "GET" | "HEAD") {
        if args.keys().any(|key| key != "path" && key != "query") {
            return None;
        }
        if let Some(query) = args.get("query") {
            let mut encode = url::form_urlencoded::Serializer::new(String::new());
            for (key, value) in query.as_object()? {
                match value {
                    Value::String(s) => {
                        encode.append_pair(key, s);
                    }
                    Value::Number(_) | Value::Bool(_) => {
                        encode.append_pair(key, &value.to_string());
                    }
                    _ => return None,
                }
            }
            uri.push('?');
            uri.push_str(&encode.finish());
        }
        Some((subpath, uri, None))
    } else {
        if args.keys().any(|key| key != "path" && key != "body") {
            return None;
        }
        let body = args.get("body").and_then(Value::as_object);
        if args.contains_key("body") && body.is_none() {
            return None;
        }
        Some((subpath, uri, args.get("body").map(Value::to_string)))
    }
}

pub(crate) async fn call(
    state: &Arc<AppState>,
    claims: &Claims,
    service: &str,
    cfg: &ServiceConfig,
    name: &str,
    arguments: &Value,
    attempt: &confirm::Attempt<'_>,
) -> Result<Value, RpcError> {
    let tool = state
        .tool_index
        .service_tools(service)
        .into_iter()
        .find(|tool| tool.name == name && may_call(service, cfg, claims, tool))
        .ok_or_else(|| RpcError::new(-32602, "Catalog tool is not granted or approved"))?;
    let binding = tool.catalog.as_ref().expect("catalog tool has a binding");
    let (subpath, uri, body) = build_arguments(binding, arguments)
        .ok_or_else(|| RpcError::new(-32602, "Invalid catalog tool arguments"))?;
    if operation::resolve_operation(cfg, &binding.method, &subpath).as_deref()
        != Some(binding.operation.as_str())
    {
        return Err(RpcError::new(
            -32602,
            "Catalog tool does not match the active gateway rule",
        ));
    }
    let confirmation = confirm::Call {
        service,
        config: cfg,
        subpath: &subpath,
        tool: None,
        arguments,
    };
    let confirmed = match confirm::gate(state, claims, attempt, &confirmation).await? {
        confirm::Gate::Answer(answer) => return Ok(answer),
        confirm::Gate::Proceed(confirmed) => confirmed,
    };
    confirm::run_confirmed(confirmed, async {
        let mut request = Request::builder().method(binding.method.as_str()).uri(uri)
            .header("accept", "application/json");
        if body.is_some() { request = request.header("content-type", "application/json"); }
        let mut request = request.body(body.map_or_else(Body::empty, Body::from))
            .map_err(|_| RpcError::new(-32602, "Invalid catalog tool request"))?;
        request.extensions_mut().insert(HubCall(claims.clone()));
        request.extensions_mut().insert(BoundCall { name: tool.name, fingerprint: tool.fingerprint });
        confirm::attach(&mut request);
        let response = proxy::proxy_handler(State(state.clone()), Path((service.to_string(),subpath)), None, request)
            .await.map_err(|_| RpcError::new(-32603, "Catalog proxy could not complete the request"))?;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 256 * 1024).await
            .map_err(|_| RpcError::new(-32603, "Catalog tool response exceeded its limit"))?;
        if status.is_success() { crate::ledger::upstream::mark("result"); }
        Ok(json!({"content":[{"type":"text","text":format!("HTTP {status}\n{}",String::from_utf8_lossy(&bytes))}],
            "isError":!status.is_success()}))
    }).await
}

pub(crate) fn still_bound(
    state: &AppState,
    service: &str,
    cfg: &ServiceConfig,
    claims: &Claims,
    bound: &BoundCall,
    op: &str,
) -> bool {
    state.tool_index.service_tools(service).iter().any(|tool| {
        tool.name == bound.name
            && tool.fingerprint == bound.fingerprint
            && tool
                .catalog
                .as_ref()
                .is_some_and(|binding| binding.operation == op)
            && may_call(service, cfg, claims, tool)
    })
}
