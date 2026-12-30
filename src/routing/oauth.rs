//! The OAuth endpoints of [`crate::oauth`]: authorization server metadata
//! (RFC 8414), the sign-in and consent page, the token endpoint, optional
//! Dynamic Client Registration, and the admin list of connected AI apps.
//!
//! The consent page is rendered here rather than in the React console so it
//! works whether or not the console is shipped, and so the page that takes
//! a password is a single small document with a strict CSP.

use crate::auth::users::{UserStore, verify_password};
use crate::oauth::grants::{NewGrant, RotateError};
use crate::oauth::{OAuthServer, SCOPE, codes::AuthCode, pkce};
use crate::routing::ratelimit::{
    LOGIN_FAILURES_PER_ACCOUNT, LOGIN_FAILURES_PER_ADDRESS, client_address,
};
use crate::state::AppState;
use axum::{
    Form, Json,
    extract::{ConnectInfo, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};

pub const METADATA_PATH: &str = "/.well-known/oauth-authorization-server";
const FAILURE_DELAY: Duration = Duration::from_millis(200);

fn server(state: &AppState) -> Option<&Arc<OAuthServer>> {
    state.oauth.get()
}

/// `GET /.well-known/oauth-authorization-server` (RFC 8414).
pub async fn metadata(State(state): State<Arc<AppState>>) -> Response {
    let Some(oauth) = server(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let issuer = oauth.issuer();
    let mut body = json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/oauth/authorize"),
        "token_endpoint": format!("{issuer}/oauth/token"),
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": [SCOPE],
        "client_id_metadata_document_supported": true,
        "authorization_response_iss_parameter_supported": true,
    });
    // ID-JAG (Enterprise-Managed Authorization) when an IdP is trusted for it.
    if state.providers.get().is_some_and(|p| p.id_jag_enabled()) {
        body["grant_types_supported"] = json!([
            "authorization_code",
            "refresh_token",
            crate::oauth::id_jag::GRANT_TYPE
        ]);
    }
    if oauth.clients.registration_enabled() {
        body["registration_endpoint"] = json!(format!("{issuer}/oauth/register"));
    }
    Json(body).into_response()
}

/// The parameters of an authorization request, from the query string or,
/// on submit, from the page's hidden fields.
#[derive(Debug, Deserialize, Default, Clone)]
pub struct AuthorizeParams {
    #[serde(default)]
    pub response_type: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub redirect_uri: String,
    #[serde(default)]
    pub code_challenge: String,
    #[serde(default)]
    pub code_challenge_method: String,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub resource: String,
    #[serde(default)]
    pub scope: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AuthorizeForm {
    #[serde(flatten)]
    pub params: AuthorizeParams,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    /// "approve" or "deny".
    #[serde(default)]
    pub decision: String,
}

/// A request that passed every check.
struct Checked {
    client_id: String,
    client_name: String,
    client_host: String,
    redirect_uri: String,
    code_challenge: String,
    state: Option<String>,
    service: String,
    resource: String,
    tools: Vec<String>,
}

enum Rejection {
    /// The client or redirect URI cannot be trusted, so show the error here
    /// instead of redirecting to a possibly hostile address.
    Page(StatusCode, String),
    /// Report to the client's (verified) redirect URI.
    Redirect(Response),
}

fn error_redirect(
    oauth: &OAuthServer,
    redirect_uri: &str,
    error: &str,
    description: &str,
    state: Option<&str>,
) -> Response {
    let mut pairs = vec![("error", error), ("error_description", description)];
    if let Some(state) = state {
        pairs.push(("state", state));
    }
    pairs.push(("iss", oauth.issuer()));
    redirect_with(redirect_uri, &pairs)
}

fn redirect_with(redirect_uri: &str, pairs: &[(&str, &str)]) -> Response {
    let Ok(mut url) = reqwest::Url::parse(redirect_uri) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    url.query_pairs_mut().extend_pairs(pairs.iter().copied());
    // 303 so the browser follows with GET after the form POST.
    Redirect::to(url.as_str()).into_response()
}

#[allow(clippy::result_large_err)]
async fn check(
    state: &AppState,
    oauth: &OAuthServer,
    p: &AuthorizeParams,
) -> Result<Checked, Rejection> {
    if p.client_id.is_empty() {
        return Err(Rejection::Page(
            StatusCode::BAD_REQUEST,
            "The request has no client_id.".into(),
        ));
    }
    let client = oauth.clients.resolve(&p.client_id).await.map_err(|e| {
        warn!(client_id = %p.client_id, "OAuth client refused: {e}");
        Rejection::Page(
            StatusCode::BAD_REQUEST,
            format!("This app can't sign in here: {e}."),
        )
    })?;
    if p.redirect_uri.is_empty() || !client.allows_redirect(&p.redirect_uri) {
        return Err(Rejection::Page(
            StatusCode::BAD_REQUEST,
            "The app asked to return to an address it has not registered.".into(),
        ));
    }
    let state_param = p.state.as_deref();
    let fail = |error: &str, description: &str| {
        Rejection::Redirect(error_redirect(
            oauth,
            &p.redirect_uri,
            error,
            description,
            state_param,
        ))
    };
    if p.response_type != "code" {
        return Err(fail(
            "unsupported_response_type",
            "only response_type=code is supported",
        ));
    }
    if p.code_challenge_method != "S256" || !pkce::valid_challenge(&p.code_challenge) {
        return Err(fail(
            "invalid_request",
            "PKCE with code_challenge_method=S256 is required",
        ));
    }
    let client_host = reqwest::Url::parse(&client.client_id)
        .ok()
        .and_then(|u| u.host_str().map(String::from))
        .unwrap_or_else(|| {
            // A registered client named itself, so say it is unverified.
            if client.is_loopback_only() {
                "unverified app on your computer".to_string()
            } else {
                "registered app".to_string()
            }
        });
    // The tool hub: every app the user's roles allow, through one URL.
    if oauth.is_hub_resource(&p.resource) {
        return Ok(Checked {
            client_id: client.client_id.clone(),
            client_name: client.display_name(),
            client_host,
            redirect_uri: p.redirect_uri.clone(),
            code_challenge: p.code_challenge.clone(),
            state: p.state.clone(),
            resource: oauth.hub_resource(),
            service: "the Amoeba tool hub".to_string(),
            tools: Vec::new(),
        });
    }
    let Some(service) = oauth.service_of_resource(&p.resource) else {
        return Err(fail(
            "invalid_target",
            "resource must be a service URL on this gateway",
        ));
    };
    let catalog = state.catalog.load();
    let Some(config) = catalog.services.get(&service) else {
        return Err(fail("invalid_target", "no such service"));
    };
    if config.public {
        return Err(fail(
            "invalid_target",
            "this service is public and needs no token",
        ));
    }
    let tools = config
        .tools
        .as_ref()
        .map(|t| t.approved.keys().cloned().collect())
        .unwrap_or_default();
    Ok(Checked {
        client_id: client.client_id.clone(),
        client_name: client.display_name(),
        client_host,
        redirect_uri: p.redirect_uri.clone(),
        code_challenge: p.code_challenge.clone(),
        state: p.state.clone(),
        resource: oauth.resource_for(&service),
        service,
        tools,
    })
}

/// `GET /oauth/authorize`: checks the request and shows sign-in and consent.
pub async fn authorize(
    State(state): State<Arc<AppState>>,
    Query(params): Query<AuthorizeParams>,
) -> Response {
    let Some(oauth) = server(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match check(&state, oauth, &params).await {
        Ok(checked) => consent_page(&state, StatusCode::OK, &checked, &params, None),
        Err(Rejection::Page(status, message)) => error_page(status, &message),
        Err(Rejection::Redirect(response)) => response,
    }
}

/// `POST /oauth/authorize`: the consent page's form.
pub async fn authorize_submit(
    State(state): State<Arc<AppState>>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Form(form): Form<AuthorizeForm>,
) -> Response {
    let Some(oauth) = server(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let checked = match check(&state, oauth, &form.params).await {
        Ok(checked) => checked,
        Err(Rejection::Page(status, message)) => return error_page(status, &message),
        Err(Rejection::Redirect(response)) => return response,
    };
    // "Sign in with ...": the IdP decides who this is, then the callback
    // issues the code ([`crate::routing::sign_in::callback`]).
    if let Some(id) = form.decision.strip_prefix("idp:") {
        let Some(providers) = state.providers.get() else {
            return error_page(StatusCode::NOT_FOUND, "No such sign-in provider.");
        };
        return match providers
            .start(
                id,
                crate::auth::providers::Purpose::OAuth(form.params.clone()),
            )
            .await
        {
            Ok(url) => Redirect::to(&url).into_response(),
            Err(e) => {
                warn!(provider = %id, "sign-in could not start: {e}");
                error_page(
                    StatusCode::BAD_GATEWAY,
                    &format!("Sign-in is unavailable: {e}"),
                )
            }
        };
    }
    if form.decision != "approve" {
        return error_redirect(
            oauth,
            &checked.redirect_uri,
            "access_denied",
            "the user declined",
            checked.state.as_deref(),
        );
    }

    // Same failure limits as POST /auth/login.
    let account_key = format!("user:{}", form.username);
    let address_key = client_address(peer.map(|p| p.0.ip()), &headers).map(|a| format!("ip:{a}"));
    let mut keys = vec![(account_key.as_str(), LOGIN_FAILURES_PER_ACCOUNT)];
    if let Some(address) = &address_key {
        keys.push((address.as_str(), LOGIN_FAILURES_PER_ADDRESS));
    }
    if state.limits.login_blocked(&keys).is_err() {
        return consent_page(
            &state,
            StatusCode::TOO_MANY_REQUESTS,
            &checked,
            &form.params,
            Some("Too many failed sign-ins. Try again later."),
        );
    }
    let store = match UserStore::load(&state.users_file) {
        Ok(store) => store,
        Err(e) => {
            error!("failed to load users file: {e}");
            return error_page(StatusCode::INTERNAL_SERVER_ERROR, "Sign-in is unavailable.");
        }
    };
    // A disabled user's password is treated as wrong: no connection starts.
    let valid = store
        .users
        .get(&form.username)
        .is_some_and(|u| verify_password(&form.password, &u.password_hash) && !u.is_disabled());
    if !valid {
        let mut failed = vec![account_key.as_str()];
        failed.extend(address_key.as_deref());
        state.limits.record_login_failure(&failed);
        tokio::time::sleep(FAILURE_DELAY).await;
        return consent_page(
            &state,
            StatusCode::UNAUTHORIZED,
            &checked,
            &form.params,
            Some("Wrong username or password."),
        );
    }
    state.limits.clear_login_failures(&account_key);
    issue_code(oauth, &checked, &form.username)
}

/// After "Sign in with ..." from the consent page: checks the request again
/// and sends the app its code for `username`.
pub async fn approve_signed_in(
    state: &AppState,
    params: &AuthorizeParams,
    username: &str,
) -> Response {
    let Some(oauth) = server(state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match check(state, oauth, params).await {
        Ok(checked) => issue_code(oauth, &checked, username),
        Err(Rejection::Page(status, message)) => error_page(status, &message),
        Err(Rejection::Redirect(response)) => response,
    }
}

fn issue_code(oauth: &OAuthServer, checked: &Checked, username: &str) -> Response {
    let code = match oauth.codes.issue(AuthCode {
        user: username.to_string(),
        client_id: checked.client_id.clone(),
        client_name: Some(checked.client_name.clone()),
        redirect_uri: checked.redirect_uri.clone(),
        code_challenge: checked.code_challenge.clone(),
        resource: checked.resource.clone(),
        scope: SCOPE.to_string(),
        issued_at: crate::auth::issued::now_secs(),
    }) {
        Ok(code) => code,
        Err(e) => return error_page(StatusCode::SERVICE_UNAVAILABLE, &e),
    };
    info!(
        user = %username,
        client = %checked.client_id,
        service = %checked.service,
        "🔐 OAuth connection approved"
    );
    let mut pairs = vec![("code", code.as_str())];
    if let Some(s) = checked.state.as_deref() {
        pairs.push(("state", s));
    }
    pairs.push(("iss", oauth.issuer()));
    redirect_with(&checked.redirect_uri, &pairs)
}

fn token_error(status: StatusCode, error: &str, description: &str) -> Response {
    no_store(
        (
            status,
            Json(json!({ "error": error, "error_description": description })),
        )
            .into_response(),
    )
}

fn no_store(mut response: Response) -> Response {
    let h = response.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

/// `POST /oauth/token`: authorization code and refresh token grants, for
/// public clients (PKCE instead of a client secret).
pub async fn token(
    State(state): State<Arc<AppState>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let Some(oauth) = server(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let get = |k: &str| form.get(k).map(String::as_str).unwrap_or_default();
    match get("grant_type") {
        "authorization_code" => code_grant(&state, oauth, &form).await,
        "refresh_token" => {
            refresh_grant(
                &state,
                oauth,
                get("refresh_token"),
                get("client_id"),
                form.get("resource"),
            )
            .await
        }
        crate::oauth::id_jag::GRANT_TYPE => id_jag_grant(&state, oauth, &form).await,
        "" => token_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "grant_type is required",
        ),
        _ => token_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "use authorization_code or refresh_token",
        ),
    }
}

async fn code_grant(
    state: &AppState,
    oauth: &OAuthServer,
    form: &HashMap<String, String>,
) -> Response {
    let get = |k: &str| form.get(k).map(String::as_str).unwrap_or_default();
    let invalid = || {
        token_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "the code is invalid, expired or already used",
        )
    };
    // Taken first, so a failed attempt still burns the code.
    let Some(code) = oauth.codes.take(get("code")) else {
        return invalid();
    };
    if code.client_id != get("client_id")
        || code.redirect_uri != get("redirect_uri")
        || !pkce::verify(get("code_verifier"), &code.code_challenge)
    {
        return invalid();
    }
    if let Some(resource) = form.get("resource")
        && oauth.canonical_resource(resource) != Some(code.resource.clone())
    {
        return token_error(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "resource does not match the authorization",
        );
    }
    let user = load_user(state, &code.user)
        .filter(|u| u.tokens_valid_after.is_none_or(|t| code.issued_at > t));
    let Some(user) = user else {
        return invalid();
    };
    let (refresh, grant_id) = oauth.grants.start(
        NewGrant {
            user: &code.user,
            client_id: &code.client_id,
            client_name: code.client_name.as_deref(),
            resource: &code.resource,
            scope: &code.scope,
        },
        oauth.refresh_ttl_secs,
    );
    issue_tokens(
        oauth,
        &code.user,
        &user,
        &code.client_id,
        &code.resource,
        &code.scope,
        &grant_id,
        Some(refresh),
    )
}

async fn refresh_grant(
    state: &AppState,
    oauth: &OAuthServer,
    refresh_token: &str,
    client_id: &str,
    resource: Option<&String>,
) -> Response {
    let invalid = || {
        token_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "the refresh token is invalid or expired",
        )
    };
    if refresh_token.is_empty() {
        return token_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "refresh_token is required",
        );
    }
    // A user who signs in with an IdP keeps connections only while the IdP
    // still knows them: asked before the token is used up, so an IdP outage
    // leaves the connection to retry.
    if let Some(grant) = oauth.grants.peek(refresh_token, client_id)
        && let Some(link) = load_user(state, &grant.user).and_then(|u| u.idp)
    {
        use crate::auth::providers::Activity;
        let activity = match state.providers.get() {
            Some(p) => p.check_active(&state.users_file, &grant.user, &link).await,
            None => Activity::Inactive("identity providers are no longer configured".into()),
        };
        // The refusal the sweep looks for: the person's other access ends too.
        if let Activity::Left { reason, refused } = &activity {
            crate::lifecycle::leaver::end_access(state, &grant.user, reason, refused).await;
        }
        match activity {
            Activity::Active => {}
            Activity::Left { reason, .. } | Activity::Inactive(reason) => {
                warn!(user = %grant.user, client = %grant.client_id, "ending an AI app connection: {reason}");
                if let Some(gone) = oauth.grants.revoke(&grant.id) {
                    state.revoke_access_tokens(&gone.live_access_tokens()).await;
                }
                return invalid();
            }
            Activity::Unavailable(reason) => {
                warn!(user = %grant.user, "cannot reach the identity provider: {reason}");
                return token_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "temporarily_unavailable",
                    "the identity provider could not be reached; try again",
                );
            }
        }
    }
    let (next, grant) = match oauth
        .grants
        .rotate(refresh_token, client_id, oauth.refresh_ttl_secs)
    {
        Ok(rotated) => rotated,
        Err(RotateError::Invalid) => return invalid(),
        Err(RotateError::Reused(grant)) => {
            warn!(
                user = %grant.user,
                client = %grant.client_id,
                "⚠️ a used refresh token was presented again; revoking the whole connection"
            );
            state
                .revoke_access_tokens(&grant.live_access_tokens())
                .await;
            return invalid();
        }
    };
    if let Some(resource) = resource
        && oauth.canonical_resource(resource).as_ref() != Some(&grant.resource)
    {
        return token_error(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "resource does not match the connection",
        );
    }
    // A removed user's connections end here even if the grant survived, and
    // so do those from before the user's tokens were ended on the server,
    // which cannot reach the gateway's list of them.
    let user = load_user(state, &grant.user)
        .filter(|u| u.tokens_valid_after.is_none_or(|t| grant.created_at > t));
    let Some(user) = user else {
        if let Some(gone) = oauth.grants.revoke(&grant.id) {
            state.revoke_access_tokens(&gone.live_access_tokens()).await;
        }
        return invalid();
    };
    issue_tokens(
        oauth,
        &grant.user,
        &user,
        &grant.client_id,
        &grant.resource,
        &grant.scope,
        &grant.id,
        Some(next),
    )
}

/// `grant_type=urn:ietf:params:oauth:grant-type:jwt-bearer` with an ID-JAG
/// ([`crate::oauth::id_jag`]): an access token for the person the company
/// IdP vouches for, created on first use, without a consent screen or a
/// refresh token.
async fn id_jag_grant(
    state: &AppState,
    oauth: &OAuthServer,
    form: &HashMap<String, String>,
) -> Response {
    let Some(providers) = state.providers.get().filter(|p| p.id_jag_enabled()) else {
        return token_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "no identity provider is trusted for ID-JAG assertions",
        );
    };
    let Some(assertion) = form.get("assertion").filter(|a| !a.is_empty()) else {
        return token_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "assertion is required",
        );
    };
    let client_id = form
        .get("client_id")
        .map(String::as_str)
        .filter(|c| !c.is_empty());
    let checked = match crate::oauth::id_jag::verify(
        providers,
        &oauth.assertions_seen,
        oauth.issuer(),
        assertion,
        client_id,
    )
    .await
    {
        Ok(a) => a,
        Err(e) => {
            warn!("ID-JAG refused: {e}");
            return token_error(StatusCode::BAD_REQUEST, "invalid_grant", &e);
        }
    };
    // The resource: the assertion's, else the request's, else the tool hub.
    let requested = form.get("resource").filter(|r| !r.is_empty());
    let canonical = |r: &str| oauth.canonical_resource(r);
    let resource = match (checked.resource.as_deref(), requested) {
        (Some(a), Some(r)) if canonical(a) != canonical(r) => {
            return token_error(
                StatusCode::BAD_REQUEST,
                "invalid_target",
                "resource does not match the assertion",
            );
        }
        (Some(r), _) => canonical(r),
        (None, Some(r)) => canonical(r),
        (None, None) => Some(oauth.hub_resource()),
    };
    let Some(resource) = resource else {
        return token_error(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "resource must be the tool hub or a service URL on this gateway",
        );
    };
    let username = match crate::auth::providers::provision(
        &state.users_file,
        &checked.provider,
        &checked.claims,
    )
    .await
    {
        Ok(u) => u,
        Err(e) => {
            warn!("ID-JAG user refused: {e}");
            return token_error(StatusCode::BAD_REQUEST, "invalid_grant", &e);
        }
    };
    let Some(user) = load_user(state, &username) else {
        return token_error(StatusCode::BAD_REQUEST, "invalid_grant", "the user is gone");
    };
    let client_name = oauth
        .clients
        .resolve(&checked.client_id)
        .await
        .ok()
        .map(|c| c.display_name());
    let until = crate::auth::issued::now_secs() + oauth.access_ttl_secs;
    let grant_id = oauth.grants.assertion_grant(
        NewGrant {
            user: &username,
            client_id: &checked.client_id,
            client_name: client_name.as_deref(),
            resource: &resource,
            scope: SCOPE,
        },
        until,
    );
    info!(user = %username, client = %checked.client_id, provider = %checked.provider.id(), "🔐 access granted by an ID-JAG assertion");
    issue_tokens(
        oauth,
        &username,
        &user,
        &checked.client_id,
        &resource,
        SCOPE,
        &grant_id,
        None,
    )
}

/// The user, unless gone or disabled: either way no token is issued, and a
/// refresh revokes the connection. Their `tokens_valid_after` counts a deleted
/// user of the same name.
fn load_user(state: &AppState, username: &str) -> Option<crate::auth::users::User> {
    let store = UserStore::load(&state.users_file)
        .inspect_err(|e| error!("failed to load users file: {e}"))
        .ok()?;
    let mut user = store.users.get(username)?.clone();
    if user.is_disabled() {
        warn!(user = %username, "refusing a token for a disabled user");
        return None;
    }
    user.tokens_valid_after = store.tokens_valid_after(username);
    Some(user)
}

#[allow(clippy::too_many_arguments)]
fn issue_tokens(
    oauth: &OAuthServer,
    username: &str,
    user: &crate::auth::users::User,
    client_id: &str,
    resource: &str,
    scope: &str,
    grant_id: &str,
    refresh_token: Option<String>,
) -> Response {
    // Roles come from the users file now, so a role change applies at the
    // next refresh.
    let (access, claims) = match oauth.issue_access_token(
        username,
        Some(&user.org_id),
        &user.roles,
        client_id,
        resource,
        scope,
    ) {
        Ok(t) => t,
        Err(e) => {
            error!("{e}");
            return token_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "could not issue a token",
            );
        }
    };
    oauth
        .grants
        .record_access_token(grant_id, &claims.jti, claims.exp as u64);
    let mut body = json!({
        "access_token": access,
        "token_type": "Bearer",
        "expires_in": oauth.access_ttl_secs,
        "scope": scope,
    });
    if let Some(refresh_token) = refresh_token {
        body["refresh_token"] = json!(refresh_token);
    }
    no_store(Json(body).into_response())
}

#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    #[serde(default)]
    pub redirect_uris: Vec<String>,
    #[serde(default)]
    pub client_name: Option<String>,
    #[serde(default)]
    pub token_endpoint_auth_method: Option<String>,
}

/// `POST /oauth/register` (RFC 7591), only when
/// `oauth.dynamic_client_registration` is on.
pub async fn register(
    State(state): State<Arc<AppState>>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(req): Json<RegisterRequest>,
) -> Response {
    let Some(oauth) = server(&state) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !oauth.clients.registration_enabled() {
        return StatusCode::NOT_FOUND.into_response();
    }
    // Registration is unauthenticated: limit it per address like requests.
    let address = client_address(peer.map(|p| p.0.ip()), &headers).unwrap_or_default();
    if let Err(retry) = state
        .limits
        .allow_request(&format!("oauth-register:{address}"), 10)
    {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, retry.to_string())],
        )
            .into_response();
    }
    if req
        .token_endpoint_auth_method
        .as_deref()
        .is_some_and(|m| m != "none")
    {
        return token_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "only public clients (token_endpoint_auth_method=none) are supported",
        );
    }
    match oauth.clients.register(req.client_name, req.redirect_uris) {
        Ok(client) => no_store(
            (
                StatusCode::CREATED,
                Json(json!({
                    "client_id": client.client_id,
                    "client_id_issued_at": crate::auth::issued::now_secs(),
                    "client_name": client.client_name,
                    "redirect_uris": client.redirect_uris,
                    "token_endpoint_auth_method": "none",
                    "grant_types": ["authorization_code", "refresh_token"],
                    "response_types": ["code"],
                })),
            )
                .into_response(),
        ),
        Err(e) => token_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            &e.to_string(),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct ConnectionsQuery {
    pub user: Option<String>,
}

/// `GET /admin/oauth/connections[?user=]`: connected AI apps.
pub async fn list_connections(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ConnectionsQuery>,
) -> Response {
    let Some(oauth) = server(&state) else {
        return Json(json!({ "enabled": false, "connections": [] })).into_response();
    };
    Json(json!({
        "enabled": true,
        "connections": oauth.grants.list(q.user.as_deref()),
    }))
    .into_response()
}

/// `DELETE /admin/oauth/connections/<id>`: ends a connection and its tokens.
pub async fn revoke_connection(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> StatusCode {
    let Some(oauth) = server(&state) else {
        return StatusCode::NOT_FOUND;
    };
    match oauth.grants.revoke(&id) {
        Some(grant) => {
            state
                .revoke_access_tokens(&grant.live_access_tokens())
                .await;
            info!(user = %grant.user, client = %grant.client_id, "OAuth connection revoked by an admin");
            StatusCode::NO_CONTENT
        }
        None => StatusCode::NOT_FOUND,
    }
}

// ---- pages ----

pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn page(status: StatusCode, title: &str, body: &str) -> Response {
    let html = format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{title}</title><style>
body{{font-family:system-ui,-apple-system,Segoe UI,sans-serif;background:#f4f5f7;color:#1f2933;margin:0;display:flex;min-height:100vh;align-items:center;justify-content:center}}
main{{background:#fff;max-width:420px;width:100%;padding:28px 32px;border-radius:12px;box-shadow:0 2px 12px rgba(0,0,0,.08)}}
h1{{font-size:20px;margin:0 0 12px}}p,li{{line-height:1.45;font-size:14px}}ul{{padding-left:20px;max-height:160px;overflow:auto}}
label{{display:block;font-size:13px;margin:12px 0 4px}}input[type=text],input[type=password]{{width:100%;box-sizing:border-box;padding:9px;border:1px solid #cbd2d9;border-radius:6px;font-size:14px}}
.row{{display:flex;gap:10px;margin-top:18px}}button{{flex:1;padding:10px;border-radius:6px;border:1px solid #cbd2d9;background:#fff;font-size:14px;cursor:pointer}}
button.primary{{background:#2563eb;border-color:#2563eb;color:#fff}}.idp{{display:flex;flex-direction:column;gap:8px;margin-top:14px}}.idp button{{flex:none}}.error{{background:#fdecea;color:#b42318;padding:8px 10px;border-radius:6px;font-size:13px}}.muted{{color:#616e7c;font-size:12px}}
</style></head><body><main>{body}</main></body></html>"#
    );
    let mut response = (status, Html(html)).into_response();
    let h = response.headers_mut();
    // No framing (clickjacking), no scripts, no third-party anything.
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub fn error_page(status: StatusCode, message: &str) -> Response {
    page(
        status,
        "Can't connect",
        &format!("<h1>Can't connect this app</h1><p>{}</p>", escape(message)),
    )
}

fn hidden(name: &str, value: &str) -> String {
    format!(
        r#"<input type="hidden" name="{name}" value="{}">"#,
        escape(value)
    )
}

fn consent_page(
    state: &AppState,
    status: StatusCode,
    c: &Checked,
    p: &AuthorizeParams,
    error: Option<&str>,
) -> Response {
    let tools = if c.tools.is_empty() {
        "<p>It can call the tools your roles allow on this service.</p>".to_string()
    } else {
        let items: String = c
            .tools
            .iter()
            .map(|t| format!("<li>{}</li>", escape(t)))
            .collect();
        format!(
            "<p>Tools on this service (your roles decide which it may call):</p><ul>{items}</ul>"
        )
    };
    let error = error
        .map(|e| format!(r#"<p class="error">{}</p>"#, escape(e)))
        .unwrap_or_default();
    let fields = [
        hidden("response_type", &p.response_type),
        hidden("client_id", &p.client_id),
        hidden("redirect_uri", &p.redirect_uri),
        hidden("code_challenge", &p.code_challenge),
        hidden("code_challenge_method", &p.code_challenge_method),
        hidden("resource", &p.resource),
        p.state
            .as_deref()
            .map(|s| hidden("state", s))
            .unwrap_or_default(),
        p.scope
            .as_deref()
            .map(|s| hidden("scope", s))
            .unwrap_or_default(),
    ]
    .concat();
    let sign_in: String = state
        .providers
        .get()
        .map(|p| p.sign_in_list())
        .unwrap_or_default()
        .iter()
        .map(|(id, name)| {
            format!(
                r#"<button type="submit" name="decision" value="idp:{}" formnovalidate>Allow, signing in with {}</button>"#,
                escape(id),
                escape(name)
            )
        })
        .collect();
    let sign_in = if sign_in.is_empty() {
        String::new()
    } else {
        format!(
            r#"<div class="idp">{sign_in}</div><p class="muted">or with a username and password:</p>"#
        )
    };
    let body = format!(
        r#"<h1>Connect {name} to {service}</h1>
<p><strong>{name}</strong> <span class="muted">({host})</span> wants to use <strong>{service}</strong> as you.</p>
{tools}{error}
<form method="post" action="/oauth/authorize">{fields}
{sign_in}<label for="u">Username</label><input id="u" type="text" name="username" autocomplete="username" required>
<label for="pw">Password</label><input id="pw" type="password" name="password" autocomplete="current-password" required>
<div class="row"><button type="submit" name="decision" value="deny" formnovalidate>Deny</button><button class="primary" type="submit" name="decision" value="approve">Allow</button></div>
</form>
<p class="muted">You will be sent back to {redirect}. An admin can disconnect this app at any time.</p>"#,
        name = escape(&c.client_name),
        host = escape(&c.client_host),
        service = escape(&c.service),
        redirect = escape(
            &reqwest::Url::parse(&c.redirect_uri)
                .ok()
                .and_then(|u| u.host_str().map(String::from))
                .unwrap_or_default()
        ),
    );
    page(status, "Connect an app", &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_html() {
        assert_eq!(
            escape(r#"<a href="x">'&'</a>"#),
            "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;"
        );
    }
}
