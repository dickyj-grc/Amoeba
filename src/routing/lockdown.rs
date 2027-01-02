//! The saved keys and the lockdown over HTTP: `/admin/keys` and
//! `/admin/lockdown`, and the guard in front of every route.

use crate::auth::Claims;
use crate::config::schema::{ServiceCatalog, ServiceConfig};
use crate::lockdown::{Done, How, Locked};
use crate::routing::ratelimit::client_address;
use crate::state::AppState;
use axum::{
    Extension, Json,
    extract::{ConnectInfo, Path, Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

/// Changing a key or locking down needs a sign-in no older than this, so a
/// stolen session alone is not enough for long.
pub const FRESH_SIGN_IN_SECS: u64 = 10 * 60;

type HttpError = (StatusCode, String);

/// Paths that answer during a lockdown: signing in, and what an admin needs
/// to renew the keys.
fn open_while_locked(path: &str) -> bool {
    let under = |root: &str| {
        path.strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };
    if ["/admin/lockdown", "/admin/keys", "/auth/oidc"]
        .into_iter()
        .any(under)
        || [
            "/healthz",
            "/readyz",
            "/auth/login",
            "/auth/providers",
            "/auth/me",
        ]
        .contains(&path)
    {
        return true;
    }
    // The rest is the console's own files.
    ![
        "/admin",
        "/auth",
        "/v1",
        "/mcp",
        "/oauth",
        "/ledger",
        "/.well-known",
    ]
    .into_iter()
    .any(under)
}

/// In front of every route: refuses the decoy key with an alert, and during
/// a lockdown everything but [`open_while_locked`].
// @lat: [[lockdown#What stays open]]
pub async fn guard(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let bearer = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.get(..7)
                .filter(|s| s.eq_ignore_ascii_case("bearer "))
                .map(|_| &v[7..])
        });
    if let Some(token) = bearer
        && state.lockdown.is_decoy(token.trim())
    {
        let peer = req.extensions().get::<ConnectInfo<SocketAddr>>();
        let address = client_address(peer.map(|p| p.0.ip()), req.headers());
        let path = req.uri().path().to_string();
        state
            .lockdown
            .decoy_used(&state.http_client, address, &path)
            .await;
        // The answer any bad token gets.
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if state.lockdown.locked().is_some() && !open_while_locked(req.uri().path()) {
        let body =
            json!({ "error": "locked_down", "message": "An admin has locked this gateway down." });
        return (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
    }
    next.run(req).await
}

fn require_fresh_sign_in(claims: &Claims) -> Result<(), HttpError> {
    let now = crate::auth::issued::now_secs();
    let fresh = claims
        .iat
        .is_some_and(|iat| now.saturating_sub(iat) <= FRESH_SIGN_IN_SECS);
    if claims.is_sign_in() && fresh {
        return Ok(());
    }
    Err((
        StatusCode::FORBIDDEN,
        "sign in to the console again first: this needs a sign-in from the last 10 minutes".into(),
    ))
}

/// One saved key, never its value.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct KeyView {
    pub app: String,
    pub key: String,
    /// Where the value goes: `app_environment` or `request_header`; empty
    /// when no installed app uses the file.
    pub used_as: Vec<&'static str>,
    /// The outside service that gets it, when it is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent_to: Option<String>,
    /// Unix seconds of the last change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_at: Option<u64>,
    /// Since the lockdown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done: Option<Done>,
}

fn uses(service: &ServiceConfig, app: &str, name: &str) -> Vec<&'static str> {
    let is = |reference: &String| crate::sealed::secret_name(reference) == name;
    let mut out = Vec::new();
    if service.env_from_secret.values().any(is) {
        out.push("app_environment");
    }
    let header = service.header_from_secret.values().any(is)
        || service
            .upstream_auth
            .as_ref()
            .and_then(|a| a.token_secret.as_ref())
            .is_some_and(is)
        || service.external.as_ref().is_some_and(|e| {
            e.credentials
                .iter()
                .any(|c| format!("{app}/{}", c.secret) == name)
        });
    if header {
        out.push("request_header");
    }
    out
}

fn key_views(
    names: Vec<(String, Option<u64>)>,
    catalog: &ServiceCatalog,
    done: &BTreeMap<String, Done>,
) -> Vec<KeyView> {
    let mut out: Vec<KeyView> = names
        .into_iter()
        .filter_map(|(name, changed_at)| {
            let (app, key) = name.split_once('/')?;
            let service = catalog.services.get(app);
            Some(KeyView {
                app: app.to_string(),
                key: key.to_string(),
                used_as: service.map(|s| uses(s, app, &name)).unwrap_or_default(),
                sent_to: service
                    .and_then(|s| s.external.as_ref())
                    .and_then(|e| url::Url::parse(&e.url).ok())
                    .and_then(|u| u.host_str().map(String::from)),
                changed_at,
                done: done.get(&name).cloned(),
            })
        })
        .collect();
    out.sort_by(|a, b| (&a.app, &a.key).cmp(&(&b.app, &b.key)));
    out
}

#[derive(Debug, Serialize)]
pub struct KeysResponse {
    pub locked: Option<LockedView>,
    pub keys: Vec<KeyView>,
}

#[derive(Debug, Serialize)]
pub struct LockedView {
    pub at: u64,
    pub by: String,
    pub reason: String,
}

impl From<Locked> for LockedView {
    fn from(l: Locked) -> Self {
        Self {
            at: l.at,
            by: l.by,
            reason: l.reason,
        }
    }
}

/// `GET /admin/keys`: every saved key and, during a lockdown, what was done.
pub async fn list_keys(
    State(state): State<Arc<AppState>>,
) -> Result<Json<KeysResponse>, HttpError> {
    let locked = state.lockdown.locked();
    let done = locked.as_ref().map(|l| l.done.clone()).unwrap_or_default();
    let names = crate::sealed::secrets_with_times(state.config_dir())
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(KeysResponse {
        locked: locked.map(Into::into),
        keys: key_views(names, &state.catalog.load(), &done),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenewKey {
    pub value: String,
}

/// `PUT /admin/keys/<app>/<key>`: saves a new value over an existing key.
/// An app that gets it in its environment restarts on its next request.
// @lat: [[lockdown#Renewing a key]]
pub async fn renew_key(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<Claims>,
    Path((app, key)): Path<(String, String)>,
    Json(body): Json<RenewKey>,
) -> Result<StatusCode, HttpError> {
    require_fresh_sign_in(&claims)?;
    let name = format!("{app}/{key}");
    let service = state.catalog.load().services.get(&app).cloned();
    let used_as = service
        .as_ref()
        .map(|s| uses(s, &app, &name))
        .unwrap_or_default();
    let value = body.value.trim_end().to_string();
    if value.is_empty() || value.len() > 8192 || value.contains('\0') {
        return Err((
            StatusCode::BAD_REQUEST,
            "the new value must be 1 to 8192 characters".into(),
        ));
    }
    if used_as.contains(&"request_header") && !value.bytes().all(|b| b.is_ascii_graphic()) {
        return Err((
            StatusCode::BAD_REQUEST,
            "this key is sent in a header, so it may not contain spaces or line breaks".into(),
        ));
    }
    crate::routing::apps_admin::app_manager(&state)
        .renew_secret(&app, &key, &value)
        .await
        .map_err(crate::routing::apps_admin::map_manager_error)?;
    tracing::info!(app = %app, key = %key, by = %claims.sub, "saved key renewed");
    crate::ledger::note_lifecycle(
        state.ledger.get(),
        crate::ledger::LifecycleEvent::new(
            &app,
            &service
                .as_ref()
                .map(crate::apps::manager::orgs_of)
                .unwrap_or_default(),
            "key.renew",
            "completed",
        )
        .cause("admin"),
    );
    state
        .lockdown
        .mark(&name, &claims.sub, How::Renewed)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if used_as.contains(&"app_environment") {
        crate::routing::apps_admin::restart_on_next_request(&state, &app).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /admin/keys/<app>/<key>/revoked`: ticks a key off that has no new
/// value, because the vendor revoked it and nothing needs it.
pub async fn mark_revoked(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<Claims>,
    Path((app, key)): Path<(String, String)>,
) -> Result<StatusCode, HttpError> {
    require_fresh_sign_in(&claims)?;
    let name = format!("{app}/{key}");
    let known = crate::sealed::secret_names(state.config_dir())
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?
        .contains(&name);
    if !known {
        return Err((StatusCode::NOT_FOUND, format!("no saved key '{name}'")));
    }
    if state.lockdown.locked().is_none() {
        return Err((
            StatusCode::CONFLICT,
            "there is no lockdown to tick it off for".into(),
        ));
    }
    tracing::info!(app = %app, key = %key, by = %claims.sub, "saved key marked as revoked");
    state
        .lockdown
        .mark(&name, &claims.sub, How::Revoked)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct StartLockdown {
    #[serde(default)]
    pub reason: String,
}

/// `POST /admin/lockdown`. There is no way back over HTTP: unlocking is
/// `amoeba-admin unlock` on the server.
pub async fn start_lockdown(
    State(state): State<Arc<AppState>>,
    Extension(claims): Extension<Claims>,
    Json(body): Json<StartLockdown>,
) -> Result<StatusCode, HttpError> {
    require_fresh_sign_in(&claims)?;
    if state.lockdown.locked().is_some() {
        return Err((
            StatusCode::CONFLICT,
            "the gateway is locked down already".into(),
        ));
    }
    state
        .lockdown
        .lock(&claims.sub, body.reason.trim())
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(StatusCode::ACCEPTED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_signing_in_and_the_keys_stay_open() {
        for open in [
            "/",
            "/assets/index.js",
            "/healthz",
            "/auth/login",
            "/auth/oidc/google/callback",
            "/admin/keys",
            "/admin/keys/stripe/KEY",
            "/admin/lockdown",
        ] {
            assert!(open_while_locked(open), "{open}");
        }
        for closed in [
            "/v1/stripe/charges",
            "/mcp",
            "/mcp/hub",
            "/oauth/token",
            "/admin/apps",
            "/admin/users",
            "/admin/keysx",
            "/auth/mcp-token",
            "/ledger",
            "/v1",
            "/auth/login/x",
        ] {
            assert!(!open_while_locked(closed), "{closed}");
        }
    }
}
