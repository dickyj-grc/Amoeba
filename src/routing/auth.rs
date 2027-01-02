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
        // After the password check, so it tells nothing to a guesser.
        if user.is_disabled() {
            return Err(StatusCode::FORBIDDEN);
        }

        // Right after a password change, which ended every token so far.
        state.wait_past_cutoff(&payload.username).await;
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

/// What a personal token is for. Each kind carries different roles and has
/// its own longest lifetime.
// @lat: [[gateway#Personal tokens]]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TokenKind {
    /// Call apps through `/mcp` and `/v1` with all of the user's roles, so
    /// an admin's token reaches the apps that grant `admin`; the admin API
    /// refuses this kind. Any signed-in user.
    #[default]
    Use,
    /// What `amoeba-mcp` needs: only the `deployer` role, which opens the
    /// deploy routes for apps this user deployed. Admins and deployers.
    Deploy,
    /// The user's full roles, `admin` included. Admins only, chosen on
    /// purpose, and shorter-lived.
    Admin,
}

impl TokenKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TokenKind::Use => "use",
            TokenKind::Deploy => "deploy",
            TokenKind::Admin => "admin",
        }
    }

    /// The longest lifetime a token of this kind may have.
    pub fn max_ttl(self) -> Duration {
        let days = match self {
            TokenKind::Use => 366,
            TokenKind::Deploy => 90,
            TokenKind::Admin => 30,
        };
        Duration::from_secs(days * 24 * 60 * 60)
    }

    /// The roles a token of this kind gets from its user's roles, or why the
    /// user may not have one.
    pub fn roles_for(self, user_roles: &[String]) -> Result<Vec<String>, String> {
        use crate::auth::middleware::{DEPLOYER_ROLE, is_admin, is_deployer};
        match self {
            // All of the user's roles, so the apps they can use answer to the
            // token; the `use` kind closes the admin API instead
            // ([`crate::auth::Claims::opens_admin_api`]).
            TokenKind::Use => Ok(user_roles.to_vec()),
            TokenKind::Deploy if is_admin(user_roles) || is_deployer(user_roles) => {
                Ok(vec![DEPLOYER_ROLE.to_string()])
            }
            TokenKind::Deploy => Err("a deploy token needs the admin or deployer role".into()),
            TokenKind::Admin if is_admin(user_roles) => Ok(user_roles.to_vec()),
            TokenKind::Admin => Err("a full admin token needs the admin role".into()),
        }
    }
}

const PERSONAL_MIN_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Deserialize)]
pub struct McpTokenRequest {
    /// Lifetime in seconds: 1 minute up to the kind's limit.
    pub ttl_seconds: u64,
    #[serde(default)]
    pub kind: TokenKind,
    /// A name to tell tokens apart, e.g. "Claude on my laptop".
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Serialize)]
pub struct McpTokenResponse {
    pub token: String,
    pub jti: String,
    pub kind: TokenKind,
    pub roles: Vec<String>,
    pub label: String,
    /// Unix seconds.
    pub expires_at: u64,
}

/// `POST /auth/mcp-token`: a personal token for the CLI, `/mcp` or
/// `amoeba-mcp`, made from a console sign-in. Any signed-in user may make a
/// `use` token with their own roles; see [`TokenKind`] for the others.
pub async fn issue_mcp_token(
    State(state): State<Arc<AppState>>,
    claims: axum::extract::Extension<Claims>,
    Json(body): Json<McpTokenRequest>,
) -> Result<Json<McpTokenResponse>, (StatusCode, String)> {
    if !claims.is_sign_in() {
        return Err((
            StatusCode::FORBIDDEN,
            "create tokens from a console sign-in, not with another token".into(),
        ));
    }
    let kind = body.kind;
    let ttl = Duration::from_secs(body.ttl_seconds);
    if !(PERSONAL_MIN_TTL..=kind.max_ttl()).contains(&ttl) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "ttl_seconds for a {} token must be between {} and {}",
                kind.as_str(),
                PERSONAL_MIN_TTL.as_secs(),
                kind.max_ttl().as_secs()
            ),
        ));
    }
    let roles = kind
        .roles_for(&claims.roles)
        .map_err(|e| (StatusCode::FORBIDDEN, e))?;
    let label: String = body.label.trim().chars().take(80).collect();
    refuse_if_ended_on_the_server(&state, &claims)?;

    let (token, issued) = state
        .jwt_engine
        .issue_personal_token(
            &claims.sub,
            claims.org_id.as_deref(),
            &roles,
            ttl,
            kind.as_str(),
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let expires_at = issued.exp as u64;
    state
        .issued_tokens
        .record(crate::auth::issued::IssuedToken {
            jti: issued.jti.clone(),
            service: String::new(),
            label: label.clone(),
            org_id: claims.org_id.clone(),
            role: roles.join(","),
            issued_at: crate::auth::issued::now_secs(),
            expires_at,
            sub: Some(claims.sub.clone()),
            kind: Some(kind.as_str().to_string()),
            request_id_authority: false,
        })
        .await;
    Ok(Json(McpTokenResponse {
        token,
        jti: issued.jti,
        kind,
        roles,
        label,
        expires_at,
    }))
}

/// `amoeba-admin` may have ended the caller's tokens a moment ago, and the
/// gateway not have noticed: a personal token made now would outlive that.
fn refuse_if_ended_on_the_server(
    state: &AppState,
    claims: &Claims,
) -> Result<(), (StatusCode, String)> {
    if state.users_live_elsewhere() {
        return Ok(());
    }
    let store = UserStore::load(&state.users_file).map_err(|e| {
        tracing::error!("failed to load users file: {e}");
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "cannot read the users file; try again".into(),
        )
    })?;
    match store.tokens_valid_after(&claims.sub) {
        Some(ended) if claims.iat.is_none_or(|iat| iat <= ended) => Err((
            StatusCode::UNAUTHORIZED,
            "this sign-in has ended; sign in again".into(),
        )),
        _ => Ok(()),
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct ListTokensQuery {
    /// Admins only: everyone's tokens, not just their own.
    #[serde(default)]
    pub all: bool,
}

/// `GET /auth/mcp-tokens`: the caller's unexpired personal tokens, metadata
/// only. An admin may pass `?all=true` for everyone's.
pub async fn list_mcp_tokens(
    State(state): State<Arc<AppState>>,
    claims: axum::extract::Extension<Claims>,
    axum::extract::Query(query): axum::extract::Query<ListTokensQuery>,
) -> Result<Json<Vec<crate::auth::issued::IssuedToken>>, (StatusCode, String)> {
    let everyone = query.all && crate::auth::middleware::has_admin_rights(&claims);
    if query.all && !everyone {
        return Err((
            StatusCode::FORBIDDEN,
            "only admins may list everyone's tokens".into(),
        ));
    }
    let sub = (!everyone).then_some(claims.sub.as_str());
    Ok(Json(state.issued_tokens.list_personal(sub).await))
}

/// `DELETE /auth/mcp-tokens/<jti>`: revokes one personal token. Users revoke
/// their own; admins revoke anyone's.
pub async fn revoke_mcp_token(
    State(state): State<Arc<AppState>>,
    claims: axum::extract::Extension<Claims>,
    axum::extract::Path(jti): axum::extract::Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let not_found = || (StatusCode::NOT_FOUND, format!("no token '{jti}'"));
    let token = state
        .issued_tokens
        .personal(&jti)
        .await
        .ok_or_else(not_found)?;
    let own = token.sub.as_deref() == Some(claims.sub.as_str());
    if !own && !crate::auth::middleware::has_admin_rights(&claims) {
        // Someone else's token looks like no token at all.
        return Err(not_found());
    }
    let Some(store) = &state.revocation_store else {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "revocation is not configured".into(),
        ));
    };
    state.issued_tokens.remove_personal(&jti).await;
    store.revoke(jti).await;
    Ok(StatusCode::NO_CONTENT)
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
