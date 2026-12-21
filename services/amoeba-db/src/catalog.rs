//! Advisory access catalog from approved definitions, without querying Postgres.

use crate::{
    Identity, Service,
    defs::{QueryMode, TableOp},
    ops::ApiError,
};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde_json::{Value, json};
use std::sync::Arc;

pub async fn get(
    State(svc): State<Arc<Service>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    if svc.identity_key.is_none() {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "Catalog requires a signed gateway identity",
        ));
    }
    let identity = Identity::from_request(&svc, &headers)?;
    if !identity.roles.iter().any(|role| role == "admin") {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Only gateway administrators can read the catalog",
        ));
    }
    let generation = svc.loaded();
    let mut resources = Vec::new();
    for (table, definition) in &generation.defs.tables {
        let actions: Vec<_> = definition
            .operations
            .keys()
            .map(|op| {
                let (kind, method, suffix) = match op {
                    TableOp::Select => ("read", "GET", "/**"),
                    TableOp::Insert => ("add", "POST", ""),
                    TableOp::Update => ("update", "PATCH", "/{key}"),
                    TableOp::Delete => ("delete", "DELETE", "/{key}"),
                };
                json!({
                    "id": op.as_str(),
                    "operation": format!("db.table.{table}.{}", op.as_str()),
                    "kind": kind,
                    "description": definition.description,
                    "match": { "path": format!("tables/{table}{suffix}"), "methods": [method] },
                })
            })
            .collect();
        resources
            .push(json!({ "id": format!("table:{table}"), "label": table, "actions": actions }));
    }
    for (name, query) in &generation.defs.queries {
        let kind = if query.mode == QueryMode::Read {
            "read"
        } else {
            "other"
        };
        resources.push(json!({
            "id": format!("query:{name}"),
            "label": name,
            "actions": [{
                "id": "run", "kind": kind, "operation": format!("db.query.{name}"),
                "description": query.description,
                "match": { "path": format!("queries/{name}"), "methods": ["POST"] },
            }],
        }));
    }
    Ok(Json(json!({ "resources": resources })))
}
