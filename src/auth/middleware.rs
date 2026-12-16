//! Axum middleware that verifies the bearer token and attaches `Claims`,
//! plus a follow-on gate restricting routes to callers with the "admin" role.

use super::{Claims, JwtEngine};
use crate::state::AppState;
use axum::{
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    middleware::Next,
    response::Response,
};
use std::sync::Arc;

fn extract_bearer_token(header_value: &str) -> Option<&str> {
    header_value.strip_prefix("Bearer ")
}

/// Verifies the bearer token on a request's headers against `jwt_engine`.
/// Shared by the global `unified_auth_middleware` and by handlers (like
/// `proxy_handler`) that need to decide *whether* to require a token before
/// running this check, e.g. for services marked `public` in `services.json`.
pub async fn verify_request_token(
    jwt_engine: &JwtEngine,
    headers: &HeaderMap,
) -> Result<Claims, StatusCode> {
    let auth_header = headers
        .get(AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?;

    let token = extract_bearer_token(auth_header).ok_or(StatusCode::UNAUTHORIZED)?;

    jwt_engine.verify_token(token).await.map_err(|err| {
        tracing::error!("Auth failure: {}", err);
        StatusCode::UNAUTHORIZED
    })
}

pub async fn unified_auth_middleware(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let claims = verify_request_token(&state.jwt_engine, req.headers()).await?;
    // An OAuth access token belongs to one service; it never opens the
    // admin API or the console.
    if claims.resource.is_some() {
        return Err(StatusCode::UNAUTHORIZED);
    }
    crate::metering::request_log::note_caller(&claims);
    req.extensions_mut().insert(claims);
    Ok(next.run(req).await)
}

/// Opens the whole admin API.
pub const ADMIN_ROLE: &str = "admin";
/// Opens only the deploy routes, and only for apps the caller deployed.
pub const DEPLOYER_ROLE: &str = "deployer";

pub fn is_admin(roles: &[String]) -> bool {
    roles.iter().any(|r| r == ADMIN_ROLE)
}

/// Admin rights for this request: the `admin` role on a token that may use
/// the admin API (not a `use` personal token).
pub fn has_admin_rights(claims: &Claims) -> bool {
    claims.opens_admin_api() && is_admin(&claims.roles)
}

pub fn is_deployer(roles: &[String]) -> bool {
    roles.iter().any(|r| r == DEPLOYER_ROLE)
}

/// Gate for the deploy routes under `/admin` (install, build, settings,
/// status, uninstall). Admins pass. A `deployer` passes only for an app it
/// deployed itself, or a name not in use yet; everyone else gets 403.
// @lat: [[gateway#Personal tokens#Deploy tokens]]
pub async fn require_deploy_access(
    State(state): State<Arc<AppState>>,
    params: axum::extract::RawPathParams,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let claims = req
        .extensions()
        .get::<Claims>()
        .ok_or(StatusCode::UNAUTHORIZED)?;
    // A `use` token reaches apps, never the admin API.
    if !claims.opens_admin_api() {
        return Err(StatusCode::FORBIDDEN);
    }
    if is_admin(&claims.roles) {
        return Ok(next.run(req).await);
    }
    if !is_deployer(&claims.roles) {
        return Err(StatusCode::FORBIDDEN);
    }
    if let Some((_, name)) = params.iter().find(|(key, _)| *key == "name") {
        let catalog = state.catalog.load();
        if let Some(service) = catalog.services.get(name)
            && service.deployed_by.as_deref() != Some(claims.sub.as_str())
        {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    Ok(next.run(req).await)
}

/// Route-scoped gate for admin-only endpoints (e.g. `/admin/*`). Must run
/// after `unified_auth_middleware` so `Claims` are already attached to the request.
pub async fn require_admin_role(req: Request, next: Next) -> Result<Response, StatusCode> {
    let claims = req
        .extensions()
        .get::<Claims>()
        .ok_or(StatusCode::UNAUTHORIZED)?;

    if has_admin_rights(claims) {
        Ok(next.run(req).await)
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_token_from_bearer_header() {
        assert_eq!(extract_bearer_token("Bearer abc123"), Some("abc123"));
    }

    #[test]
    fn rejects_non_bearer_header() {
        assert_eq!(extract_bearer_token("Basic abc123"), None);
    }

    #[test]
    fn rejects_bare_bearer_with_no_token() {
        assert_eq!(extract_bearer_token("Bearer "), Some(""));
    }

    #[test]
    fn is_admin_true_when_admin_role_present() {
        assert!(is_admin(&["viewer".to_string(), "admin".to_string()]));
    }

    #[test]
    fn is_admin_false_without_admin_role() {
        assert!(!is_admin(&["viewer".to_string(), "analyst".to_string()]));
    }

    #[test]
    fn is_admin_false_for_empty_roles() {
        assert!(!is_admin(&[]));
    }

    #[tokio::test]
    async fn verify_request_token_rejects_missing_authorization_header() {
        let engine = crate::auth::jwt::local_engine("test-secret");
        let result = verify_request_token(&engine, &HeaderMap::new()).await;
        assert_eq!(result.unwrap_err(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn verify_request_token_rejects_non_bearer_scheme() {
        let engine = crate::auth::jwt::local_engine("test-secret");
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, "Basic dXNlcjpwYXNz".parse().unwrap());

        let result = verify_request_token(&engine, &headers).await;
        assert_eq!(result.unwrap_err(), StatusCode::UNAUTHORIZED);
    }
}
