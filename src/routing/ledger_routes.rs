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

// --- Activity page reads -------------------------------
//
// `GET /admin/activity/{requests,request,lifecycle,summary}` are mounted with
// the other admin routes, behind `require_admin_role`: who else may read
// request records is undecided, so only an admin reads,
// and only rows of the admin token's own organisation. A token without an
// organisation gets 403 `no_organisation`. Unknown, repeated or out-of-range
// parameters get 400; a gateway without a ledger answers 404.

use crate::ledger::activity::{MAX_PAGE, RequestQuery};
use crate::metering::request_log::is_valid_request_id;

const ACTIVITY_DEFAULT_LIMIT: usize = 50;
const MAX_WINDOW_HOURS: i64 = 720;
const DEFAULT_WINDOW_HOURS: i64 = 24;
const MAX_NAME_LEN: usize = 128;
const REQUEST_OUTCOMES: [&str; 6] = [
    "ok",
    "rejected",
    "app_error",
    "mcp_error",
    "error",
    "incomplete",
];

fn no_organisation() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": "no_organisation",
            "detail": "activity is read per organisation and this token has none",
        })),
    )
        .into_response()
}

/// An app or tool name to filter by: printable ASCII without spaces.
fn name_param(v: &str) -> Option<String> {
    (!v.is_empty() && v.len() <= MAX_NAME_LEN && v.bytes().all(|b| b.is_ascii_graphic()))
        .then(|| v.to_string())
}

fn flag(v: &str) -> Option<bool> {
    match v {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Parsed list parameters shared by the request and lifecycle pages.
struct Page {
    before: Option<i64>,
    limit: usize,
}

impl Page {
    fn new() -> Self {
        Page {
            before: None,
            limit: ACTIVITY_DEFAULT_LIMIT,
        }
    }

    /// Takes `before` and `limit`; `Some(Err)` for a bad value, `None` when
    /// the key is not one of them.
    fn take(&mut self, k: &str, v: &str) -> Option<Result<(), Response>> {
        match k {
            "before" => Some(match v.parse::<i64>() {
                Ok(b) if b > 0 && self.before.is_none() => {
                    self.before = Some(b);
                    Ok(())
                }
                _ => Err(bad_request("before must be a positive integer, given once")),
            }),
            "limit" => Some(match v.parse::<usize>() {
                Ok(l) if (1..=MAX_PAGE).contains(&l) => {
                    self.limit = l;
                    Ok(())
                }
                _ => Err(bad_request("limit must be 1..=100")),
            }),
            _ => None,
        }
    }
}

/// Runs one ledger read off the async workers and answers its JSON.
async fn answer_read<F>(state: &AppState, claims: &Claims, read: F) -> Response
where
    F: FnOnce(&crate::ledger::Ledger, String) -> Result<serde_json::Value, String> + Send + 'static,
{
    let Some(ledger) = state.ledger.get().cloned() else {
        return not_found();
    };
    let Some(org) = claims.org_id.clone().filter(|o| !o.is_empty()) else {
        return no_organisation();
    };
    match tokio::task::spawn_blocking(move || read(&ledger, org)).await {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(e)) => {
            tracing::error!(error = %e, "activity read failed");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "activity read task failed");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

/// `GET /admin/activity/requests`: stored HTTP request records, newest first.
pub async fn activity_requests(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<Claims>,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    let mut page = Page::new();
    let (mut outcome, mut app, mut tool) = (None, None, None);
    let (mut uninspected, mut console_reads) = (None, None);
    for (k, v) in &params {
        if let Some(r) = page.take(k, v) {
            if let Err(e) = r {
                return e;
            }
            continue;
        }
        let ok = match k.as_str() {
            "outcome" if outcome.is_none() && REQUEST_OUTCOMES.contains(&v.as_str()) => {
                outcome = Some(v.clone());
                true
            }
            "app" if app.is_none() => {
                app = name_param(v);
                app.is_some()
            }
            "tool" if tool.is_none() => {
                tool = name_param(v);
                tool.is_some()
            }
            "uninspected" if uninspected.is_none() => {
                uninspected = flag(v);
                uninspected.is_some()
            }
            "console_reads" if console_reads.is_none() => {
                console_reads = flag(v);
                console_reads.is_some()
            }
            _ => false,
        };
        if !ok {
            return bad_request("unknown, repeated or invalid parameter");
        }
    }
    answer_read(&state, &claims, move |ledger, org| {
        ledger.activity_requests(&RequestQuery {
            org,
            before: page.before,
            limit: page.limit,
            outcome,
            app,
            tool,
            uninspected_only: uninspected.unwrap_or(false),
            include_console_reads: console_reads.unwrap_or(false),
        })
    })
    .await
}

/// `GET /admin/activity/request?request_id=`: one request ID's records.
pub async fn activity_request(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<Claims>,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    let mut request_id = None;
    for (k, v) in &params {
        match k.as_str() {
            "request_id" if request_id.is_none() && is_valid_request_id(v) => {
                request_id = Some(v.clone())
            }
            _ => return bad_request("request_id is required, once, as a valid request ID"),
        }
    }
    let Some(request_id) = request_id else {
        return bad_request("request_id is required");
    };
    answer_read(&state, &claims, move |ledger, org| {
        ledger.activity_lookup(&org, &request_id)
    })
    .await
}

/// `GET /admin/activity/lifecycle`: application lifecycle events, newest first.
pub async fn activity_lifecycle(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<Claims>,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    let mut page = Page::new();
    let mut app = None;
    for (k, v) in &params {
        if let Some(r) = page.take(k, v) {
            if let Err(e) = r {
                return e;
            }
            continue;
        }
        match k.as_str() {
            "app" if app.is_none() && name_param(v).is_some() => app = name_param(v),
            _ => return bad_request("unknown, repeated or invalid parameter"),
        }
    }
    answer_read(&state, &claims, move |ledger, org| {
        ledger.activity_lifecycle(&org, app.as_deref(), page.before, page.limit)
    })
    .await
}

/// `GET /admin/activity/summary?window_hours=`: counts for the last hours.
pub async fn activity_summary(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<Claims>,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    let mut hours = None;
    for (k, v) in &params {
        match (k.as_str(), v.parse::<i64>()) {
            ("window_hours", Ok(h)) if hours.is_none() && (1..=MAX_WINDOW_HOURS).contains(&h) => {
                hours = Some(h)
            }
            _ => return bad_request("only window_hours, 1..=720, once"),
        }
    }
    let hours = hours.unwrap_or(DEFAULT_WINDOW_HOURS);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    answer_read(&state, &claims, move |ledger, org| {
        ledger.activity_summary(&org, now - hours * 3_600_000, now)
    })
    .await
}
