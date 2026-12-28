//! Signing in with an identity provider (`[[auth.providers]]`) and
//! `GET /auth/me`.
//!
//! - `GET /auth/providers`: the sign-in buttons, public.
//! - `GET /auth/oidc/<id>/start`: sends the browser to the IdP.
//! - `GET /auth/oidc/<id>/callback`: back from the IdP; creates the user on
//!   first sign-in, then either hands the console a token in the URL
//!   fragment or, when started from the OAuth consent page, gives the AI app
//!   its code.

use crate::auth::providers::Purpose;
use crate::auth::{AuthMode, Claims};
use crate::state::AppState;
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, warn};

const CONSOLE_TOKEN_TTL: Duration = Duration::from_secs(3600);

/// `GET /auth/providers`: which "Sign in with ..." buttons to show.
pub async fn list_providers(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let providers: Vec<_> = state
        .providers
        .get()
        .map(|p| p.sign_in_list())
        .unwrap_or_default()
        .into_iter()
        .map(|(id, name)| json!({ "id": id, "name": name, "start": format!("/auth/oidc/{id}/start") }))
        .collect();
    Json(json!({ "providers": providers }))
}

/// Back to the console with an error it shows on the sign-in screen.
fn console_error(message: &str) -> Response {
    let encoded: String = url::form_urlencoded::byte_serialize(message.as_bytes()).collect();
    Redirect::to(&format!("/#amoeba_error={encoded}")).into_response()
}

/// `GET /auth/oidc/<id>/start`: a console sign-in.
pub async fn start(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let Some(providers) = state.providers.get() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match providers.start(&id, Purpose::Console).await {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(e) => {
            warn!(provider = %id, "sign-in could not start: {e}");
            console_error(&format!("Sign-in is unavailable: {e}"))
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_description: Option<String>,
}

/// `GET /auth/oidc/<id>/callback`.
pub async fn callback(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let Some(providers) = state.providers.get() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(pending) = q
        .state
        .as_deref()
        .and_then(|s| providers.take_pending(s))
        .filter(|p| p.provider == id)
    else {
        return console_error("The sign-in expired or was already used. Try again.");
    };
    let fail = |message: String| match &pending.purpose {
        Purpose::Console => console_error(&message),
        Purpose::OAuth(_) => crate::routing::oauth::error_page(StatusCode::FORBIDDEN, &message),
    };
    if let Some(err) = q.error.as_deref() {
        let detail = q.error_description.as_deref().unwrap_or(err);
        return fail(format!("The identity provider said no: {detail}"));
    }
    let Some(code) = q.code.as_deref() else {
        return fail("The identity provider sent no code.".into());
    };
    let username = match providers.finish(&state.users_file, &pending, code).await {
        Ok(u) => u,
        Err(e) => {
            warn!(provider = %id, "sign-in failed: {e}");
            return fail(format!("Sign-in failed: {e}"));
        }
    };
    // Back after the identity provider had refused them.
    if let Err(e) = state.restore_returned(&username).await {
        error!(user = %username, "signed in, but the account could not be enabled again: {e:?}");
        return fail("Sign-in failed: the account could not be enabled again; try again.".into());
    }
    match pending.purpose {
        Purpose::Console => console_token(&state, &username),
        Purpose::OAuth(params) => {
            crate::routing::oauth::approve_signed_in(&state, &params, &username).await
        }
    }
}

fn console_token(state: &AppState, username: &str) -> Response {
    let user = match crate::auth::users::UserStore::load(&state.users_file) {
        Ok(store) => store.users.get(username).cloned(),
        Err(e) => {
            error!("failed to load users file: {e}");
            None
        }
    };
    let Some(user) = user else {
        return console_error("Sign-in failed: the user is gone.");
    };
    if user.is_disabled() {
        return console_error("Sign-in failed: the account is disabled.");
    }
    match state.jwt_engine.issue_token_with_claims(
        username,
        Some(&user.org_id),
        &user.roles,
        CONSOLE_TOKEN_TTL,
    ) {
        // In the fragment, so it never reaches a server log or a Referer.
        Ok((token, claims)) => {
            Redirect::to(&format!("/#amoeba_token={token}&expires_at={}", claims.exp))
                .into_response()
        }
        Err(e) => {
            error!("failed to issue token: {e}");
            console_error("Sign-in failed: could not issue a token.")
        }
    }
}

/// `GET /auth/me`: who the token is and what Amoeba read from it, so an
/// admin can check an IdP's claim mapping.
pub async fn me(
    State(state): State<Arc<AppState>>,
    claims: axum::extract::Extension<Claims>,
) -> Json<serde_json::Value> {
    let jwks = matches!(state.jwt_engine.mode, AuthMode::Jwks { .. });
    let token = if jwks {
        "identity_provider"
    } else {
        match claims.kind.as_deref() {
            Some("service") => "service",
            Some(_) => "personal",
            None if claims.via.is_some() => "delegated",
            None => "sign_in",
        }
    };
    let provider = (!jwks)
        .then(|| crate::auth::users::UserStore::load(&state.users_file).ok())
        .flatten()
        .and_then(|s| s.users.get(&claims.sub).and_then(|u| u.idp.clone()))
        .map(|l| l.provider);
    Json(json!({
        "sub": claims.sub,
        "org_id": claims.org_id,
        "roles": claims.roles,
        "jti": claims.jti,
        "expires_at": claims.exp,
        "token": token,
        "kind": claims.kind,
        "services": claims.svc,
        "admin_api": crate::auth::middleware::has_admin_rights(&claims),
        "provider": provider,
        "auth_mode": if jwks { "jwks" } else { "local_jwt" },
    }))
}
