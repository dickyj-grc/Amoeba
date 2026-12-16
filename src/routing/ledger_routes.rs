//! HTTP reads of the work ledger ([`crate::ledger`]).
//!
//! `GET /ledger?work_id=&after=&limit=` takes any token `JwtEngine` verifies
//! (through `unified_auth_middleware`). The org is always the token's; a
//! non-admin sees only works they own; admin rights (an admin-capable token
//! with the `admin` role) open the works of their own org only. Unknown,
//! other-tenant and other-owner works get the same 404.
//!
//! `GET /admin/ledger/status` sits behind `require_admin_role`: queue and
//! instance counters are never shown to an ordinary user.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde_json::json;

use crate::auth::Claims;
use crate::auth::middleware::has_admin_rights;
use crate::state::AppState;

const MAX_LIMIT: usize = 200;
const DEFAULT_LIMIT: usize = 50;

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"error": "not_found"}))).into_response()
}

fn bad_request(what: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": "bad_request", "detail": what})),
    )
        .into_response()
}

pub async fn read_work(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<Claims>,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    let Some(ledger) = state.ledger.get().cloned() else {
        return not_found();
    };
    let (mut work_id, mut after, mut limit) = (None, 0i64, DEFAULT_LIMIT);
    for (k, v) in &params {
        match k.as_str() {
            "work_id" if work_id.is_none() && !v.is_empty() && v.len() <= 128 => {
                work_id = Some(v.clone())
            }
            "after" => match v.parse::<i64>() {
                Ok(a) if a >= 0 => after = a,
                _ => return bad_request("after must be a non-negative integer"),
            },
            "limit" => match v.parse::<usize>() {
                Ok(l) if (1..=MAX_LIMIT).contains(&l) => limit = l,
                _ => return bad_request("limit must be 1..=200"),
            },
            _ => return bad_request("unknown or repeated parameter"),
        }
    }
    let Some(work_id) = work_id else {
        return bad_request("work_id is required");
    };
    let is_admin = has_admin_rights(&claims);
    let result = tokio::task::spawn_blocking(move || {
        ledger.read_work(&claims, is_admin, &work_id, after, limit)
    })
    .await;
    match result {
        Ok(Ok(Some(page))) => Json(page).into_response(),
        Ok(Ok(None)) => not_found(),
        Ok(Err(e)) => {
            tracing::error!(error = %e, "ledger read failed");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "ledger read task failed");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

pub async fn admin_status(State(state): State<Arc<AppState>>) -> Response {
    match state.ledger.get() {
        Some(ledger) => Json(ledger.admin_status()).into_response(),
        None => not_found(),
    }
}
