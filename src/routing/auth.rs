//! Public authentication handlers: login (username/password -> JWT) and token
//! revocation (admin-only).

use crate::auth::Claims;
use crate::auth::users::UserStore;
use crate::routing::ratelimit::{
    LOGIN_FAILURES_PER_ACCOUNT, LOGIN_FAILURES_PER_ADDRESS, client_address,
};
use crate::state::AppState;
use axum::{
    extract::{ConnectInfo, Json, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tracing::error;

const DEFAULT_TOKEN_TTL_SECONDS: u64 = 3600;
const LOGIN_FAILURE_DELAY: Duration = Duration::from_millis(200);

#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Serialize)]
pub struct LoginResponse {
    pub token: String,
    pub expires_at: usize,
}

/// Exchanges a username/password for a short-lived JWT.
/// Returns a generic 401 on any failure to avoid user enumeration, and 429
/// with `Retry-After` after too many recent failures for the account or the
/// client address ([`crate::routing::ratelimit`]).
pub async fn login(
    State(state): State<Arc<AppState>>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(payload): Json<LoginRequest>,
) -> Response {
    let account_key = format!("user:{}", payload.username);
    let address_key = client_address(peer.map(|p| p.0.ip()), &headers).map(|a| format!("ip:{a}"));
    let mut keys = vec![(account_key.as_str(), LOGIN_FAILURES_PER_ACCOUNT)];
    if let Some(address) = &address_key {
        keys.push((address.as_str(), LOGIN_FAILURES_PER_ADDRESS));
    }
    if let Err(retry_after) = state.limits.login_blocked(&keys) {
        tracing::warn!(user = %payload.username, address = ?address_key, "sign-in blocked after repeated failures");
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, retry_after.to_string())],
            "too many failed sign-ins; try again later",
        )
            .into_response();
    }

    let result: Result<Json<LoginResponse>, StatusCode> = async {
        let store = UserStore::load(&state.users_file).map_err(|e| {
            error!("failed to load users file: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

        let user = store
            .users
            .get(&payload.username)
            .ok_or(StatusCode::UNAUTHORIZED)?;

        if !crate::auth::users::verify_password(&payload.password, &user.password_hash) {
            return Err(StatusCode::UNAUTHORIZED);
        }

        let ttl = token_ttl();
        let token = state
            .jwt_engine
            .issue_token(&payload.username, Some(&user.org_id), &user.roles, ttl)
            .map_err(|e| {
                error!("failed to issue token: {}", e);
                StatusCode::INTERNAL_SERVER_ERROR
            })?;

        let exp = crate::auth::jwt::exp_from_now(ttl).map_err(|e| {
            error!("failed to compute expiry: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

        Ok(Json(LoginResponse {
            token,
            expires_at: exp,
        }))
    }
    .await;

    match result {
        Ok(response) => {
            state.limits.clear_login_failures(&account_key);
            response.into_response()
        }
        Err(status) => {
            if status == StatusCode::UNAUTHORIZED {
                let mut failed = vec![account_key.as_str()];
                failed.extend(address_key.as_deref());
                state.limits.record_login_failure(&failed);
            }
            tokio::time::sleep(LOGIN_FAILURE_DELAY).await;
            status.into_response()
        }
    }
}

/// How long an MCP admin token may live. `0` means no calendar expiry: the
/// JWT still carries a far `exp`, because verifiers require one.
const MCP_NEVER_TTL: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);
const MCP_MIN_TTL: Duration = Duration::from_secs(60);
const MCP_MAX_TTL: Duration = Duration::from_secs(366 * 24 * 60 * 60);

#[derive(Debug, Deserialize)]
pub struct McpTokenRequest {
    /// Lifetime in seconds. `0` does not expire. Anything else is 1 minute to 366 days.
    pub ttl_seconds: u64,
}

#[derive(Debug, Serialize)]
pub struct McpTokenResponse {
    pub token: String,
    /// Unix seconds, or absent when the caller chose no expiry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

/// Mints a token with the signed-in user's roles for the gateway MCP.
/// The one-hour login token stays the console session; this one is what an
/// AI client keeps.
pub async fn issue_mcp_token(
    State(state): State<Arc<AppState>>,
    claims: axum::extract::Extension<Claims>,
    Json(body): Json<McpTokenRequest>,
) -> Result<Json<McpTokenResponse>, (StatusCode, String)> {
    let never = body.ttl_seconds == 0;
    let ttl = if never {
        MCP_NEVER_TTL
    } else {
        let ttl = Duration::from_secs(body.ttl_seconds);
        if !(MCP_MIN_TTL..=MCP_MAX_TTL).contains(&ttl) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "ttl_seconds must be 0 (no expiry) or between {} and {}",
                    MCP_MIN_TTL.as_secs(),
                    MCP_MAX_TTL.as_secs()
                ),
            ));
        }
        ttl
    };

    let token = state
        .jwt_engine
        .issue_token(&claims.sub, claims.org_id.as_deref(), &claims.roles, ttl)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let expires_at = if never {
        None
    } else {
        Some(
            crate::auth::jwt::exp_from_now(ttl).map_err(|e| (StatusCode::BAD_REQUEST, e))? as u64,
        )
    };
    Ok(Json(McpTokenResponse { token, expires_at }))
}

/// Revokes the JWT presented in the request. Requires a valid token with the
/// "admin" role. The revocation is persisted (default `/etc/amoeba/revoked_tokens.json`)
/// so it survives process restarts.
pub async fn revoke(
    State(state): State<Arc<AppState>>,
    claims: axum::extract::Extension<Claims>,
) -> Result<StatusCode, StatusCode> {
    let is_admin = claims.roles.iter().any(|r| r == "admin");
    if !is_admin {
        return Err(StatusCode::FORBIDDEN);
    }

    if let Some(store) = &state.revocation_store {
        store.revoke(claims.jti.clone()).await;
        Ok(StatusCode::NO_CONTENT)
    } else {
        // Revocation is not configured; this should not happen in normal operation.
        error!("revocation store is not configured");
        Err(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

fn token_ttl() -> Duration {
    let seconds: u64 = std::env::var("AMOEBA_TOKEN_TTL_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_TOKEN_TTL_SECONDS);
    Duration::from_secs(seconds)
}
