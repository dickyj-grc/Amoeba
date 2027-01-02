//! HTTP handlers for `/admin/users`. Gated by `auth::middleware::require_admin_role`,
//! which must run after `unified_auth_middleware` on these routes.
//!
//! The console's Users page uses these. Rules that keep the gateway usable
//! live here, not only in the UI: the last admin cannot be deleted, demoted
//! or disabled, an admin cannot delete, demote or disable themselves, and a
//! password or role change takes effect on the user's connected AI apps at
//! once.

use crate::apps::hub::may_call;
use crate::auth::users::{USERS_LOCK_TIMEOUT, User, UserStore, UserStoreError, UsersFileLock};
use crate::auth::{AuthMode, Claims};
use crate::config::schema::{InterfaceType, ServiceCatalog};
use crate::routing::operation::authorize;
use crate::state::{AccessChangeError, AppState};
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;
use tokio::sync::Mutex;

pub const ADMIN_ROLE: &str = "admin";
pub const MIN_PASSWORD_LEN: usize = 8;
pub const MAX_USERNAME_LEN: usize = 64;

#[derive(Debug, Deserialize)]
pub struct CreateUserRequest {
    pub username: String,
    pub password: String,
    pub roles: Vec<String>,
    pub org_id: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct UpdateUserRequest {
    pub password: Option<String>,
    pub roles: Option<Vec<String>>,
    pub org_id: Option<String>,
}

type HttpError = (StatusCode, String);

fn to_http_error(e: UserStoreError) -> HttpError {
    match e {
        UserStoreError::AlreadyExists(_) => (StatusCode::CONFLICT, e.to_string()),
        UserStoreError::NotFound(_) => (StatusCode::NOT_FOUND, e.to_string()),
        UserStoreError::Hash(_) | UserStoreError::Io(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}

fn bad_request(message: impl Into<String>) -> HttpError {
    (StatusCode::BAD_REQUEST, message.into())
}

/// Read-modify-write of `users.json` happens one request at a time, so two
/// admins saving at once cannot overwrite each other.
pub fn users_lock() -> &'static Mutex<()> {
    static LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Takes [`users_lock`], then the lock shared with `amoeba-admin`; every
/// change in the gateway takes them in this order. The first is returned even
/// when the second fails, for a disable, which then still acts in memory.
///
/// The time limit counts from the call: requests queued behind a stuck
/// process give up together, not one after the other.
pub async fn lock_users(
    users_file: &str,
) -> (
    tokio::sync::MutexGuard<'static, ()>,
    Result<UsersFileLock, UserStoreError>,
) {
    let deadline = std::time::Instant::now() + USERS_LOCK_TIMEOUT;
    let guard = users_lock().lock().await;
    let file = UsersFileLock::acquire_until(users_file, deadline).await;
    (guard, file)
}

/// Users live in `users.json` only in local JWT mode; with an outside
/// identity provider they are managed there.
fn require_local_users(state: &AppState) -> Result<(), HttpError> {
    match state.jwt_engine.mode {
        AuthMode::LocalJwt { .. } => Ok(()),
        AuthMode::Jwks { .. } => Err((
            StatusCode::CONFLICT,
            "users are managed in your identity provider (auth.mode = \"jwks\")".to_string(),
        )),
    }
}

pub fn validate_username(username: &str) -> Result<(), HttpError> {
    let ok = !username.is_empty()
        && username.len() <= MAX_USERNAME_LEN
        && username
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'));
    if ok {
        Ok(())
    } else {
        Err(bad_request(format!(
            "username must be 1–{MAX_USERNAME_LEN} letters, digits, '.', '_', '-' or '@'"
        )))
    }
}

pub fn validate_password(password: &str) -> Result<(), HttpError> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(bad_request(format!(
            "password must be at least {MIN_PASSWORD_LEN} characters"
        )));
    }
    Ok(())
}

/// Trims, drops empties and duplicates. Commas are refused: roles travel to
/// apps comma-separated in `x-amoeba-roles`.
pub fn normalize_roles(roles: Vec<String>) -> Result<Vec<String>, HttpError> {
    let mut out: Vec<String> = Vec::new();
    for role in roles {
        let role = role.trim().to_string();
        if role.is_empty() {
            continue;
        }
        if role.contains(',') || role.chars().any(char::is_whitespace) {
            return Err(bad_request(format!(
                "role '{role}' may not contain commas or spaces"
            )));
        }
        if !out.contains(&role) {
            out.push(role);
        }
    }
    Ok(out)
}

fn validate_org(org: &str) -> Result<String, HttpError> {
    let org = org.trim();
    if org.is_empty() {
        return Err(bad_request("org_id is required"));
    }
    Ok(org.to_string())
}

pub fn is_admin(user: &User) -> bool {
    user.roles.iter().any(|r| r == ADMIN_ROLE)
}

/// Admins who can still sign in: a disabled admin does not keep the
/// gateway manageable, so it does not count toward the last-admin rule.
pub fn enabled_admin_count(store: &UserStore) -> usize {
    store
        .users
        .values()
        .filter(|u| is_admin(u) && !u.is_disabled())
        .count()
}

pub async fn create_user(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<CreateUserRequest>,
) -> Result<StatusCode, HttpError> {
    require_local_users(&state)?;
    validate_username(&payload.username)?;
    validate_password(&payload.password)?;
    let roles = normalize_roles(payload.roles)?;
    let org = validate_org(&payload.org_id)?;

    let (_guard, file_lock) = lock_users(&state.users_file).await;
    let _file_lock = file_lock.map_err(to_http_error)?;
    let mut store = UserStore::load(&state.users_file).map_err(to_http_error)?;
    store
        .add_user(&payload.username, &payload.password, roles, org)
        .map_err(to_http_error)?;
    store.save(&state.users_file).map_err(to_http_error)?;

    Ok(StatusCode::CREATED)
}

pub async fn update_user(
    State(state): State<Arc<AppState>>,
    caller: Option<Extension<Claims>>,
    Path(username): Path<String>,
    Json(payload): Json<UpdateUserRequest>,
) -> Result<StatusCode, HttpError> {
    require_local_users(&state)?;
    if payload.password.is_none() && payload.roles.is_none() && payload.org_id.is_none() {
        return Err(bad_request(
            "nothing to update: provide password, roles, and/or org_id",
        ));
    }
    if let Some(password) = &payload.password {
        validate_password(password)?;
    }
    let roles = payload.roles.map(normalize_roles).transpose()?;
    let org = payload.org_id.as_deref().map(validate_org).transpose()?;

    let (_guard, file_lock) = lock_users(&state.users_file).await;
    let _file_lock = file_lock.map_err(to_http_error)?;
    let mut store = UserStore::load(&state.users_file).map_err(to_http_error)?;
    let was_admin = store
        .users
        .get(&username)
        .map(|u| is_admin(u) && !u.is_disabled())
        .ok_or_else(|| to_http_error(UserStoreError::NotFound(username.clone())))?;
    let roles_changed = roles
        .as_ref()
        .is_some_and(|r| store.users.get(&username).is_some_and(|u| u.roles != *r));
    if let Some(new_roles) = &roles
        && was_admin
        && !new_roles.iter().any(|r| r == ADMIN_ROLE)
    {
        if caller.as_ref().is_some_and(|c| c.sub == username) {
            return Err((
                StatusCode::CONFLICT,
                "you cannot remove your own admin role; ask another admin".to_string(),
            ));
        }
        if enabled_admin_count(&store) <= 1 {
            return Err((
                StatusCode::CONFLICT,
                format!("'{username}' is the last admin; make someone else admin first"),
            ));
        }
    }
    let password_changed = payload.password.is_some();
    store
        .update_user(&username, payload.password.as_deref(), roles, org)
        .map_err(to_http_error)?;
    // Whoever knew the old password may be signed in, and tokens carry the
    // roles they were made with. Also the caller's own: they sign in again.
    let now = crate::auth::issued::now_secs();
    if let Some(user) = store.users.get_mut(&username) {
        if password_changed {
            user.end_tokens(now);
        } else if roles_changed {
            user.end_sign_ins(now);
        }
    }
    store.save(&state.users_file).map_err(to_http_error)?;
    // In memory before the lock is free, as `follow_users_file` expects.
    if password_changed || roles_changed {
        state.refuse_tokens_before(&username, now);
    }
    drop((_file_lock, _guard));

    // A new password ends every connected AI app; new roles keep them, and
    // the next refresh carries the new roles.
    if password_changed {
        state.revoke_oauth_for_user(&username).await;
    } else if roles_changed {
        state.revoke_oauth_access_tokens_for_user(&username).await;
    }
    // Personal tokens carry the roles they were made with, so they end too.
    if password_changed || roles_changed {
        state.revoke_personal_tokens_for_user(&username).await;
    }
    Ok(StatusCode::OK)
}

pub async fn delete_user(
    State(state): State<Arc<AppState>>,
    caller: Option<Extension<Claims>>,
    Path(username): Path<String>,
) -> Result<StatusCode, HttpError> {
    require_local_users(&state)?;
    if caller.as_ref().is_some_and(|c| c.sub == username) {
        return Err((
            StatusCode::CONFLICT,
            "you cannot delete yourself; ask another admin".to_string(),
        ));
    }
    let (_guard, file_lock) = lock_users(&state.users_file).await;
    let _file_lock = file_lock.map_err(to_http_error)?;
    let mut store = UserStore::load(&state.users_file).map_err(to_http_error)?;
    let last_admin = store
        .users
        .get(&username)
        .is_some_and(|u| is_admin(u) && !u.is_disabled());
    if last_admin && enabled_admin_count(&store) <= 1 {
        return Err((
            StatusCode::CONFLICT,
            format!("'{username}' is the last admin and cannot be deleted"),
        ));
    }
    store.delete_user(&username).map_err(to_http_error)?;
    store.save(&state.users_file).map_err(to_http_error)?;
    drop((_file_lock, _guard));
    // Tokens of the deleted user stay refused; a new user of that name,
    // who would otherwise inherit a disable, gets tokens from now on.
    state.cut_off_user(&username, false, crate::auth::issued::now_secs());
    // Their connected AI apps stop working now, not when tokens expire.
    state.revoke_oauth_for_user(&username).await;
    state.revoke_personal_tokens_for_user(&username).await;
    if let Some(providers) = state.providers.get() {
        providers.sessions.remove(&username);
    }

    Ok(StatusCode::NO_CONTENT)
}

/// What a user's roles unlock on one service.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Reach {
    pub service: String,
    /// Operations from the service's permissions the user may perform.
    pub operations: Vec<String>,
    /// For MCP apps: approved tools the user may call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
pub struct UserView {
    pub username: String,
    pub roles: Vec<String>,
    pub org_id: String,
    pub is_admin: bool,
    /// Services the user can use, and how; admins reach everything through
    /// the admin API as well.
    pub can_reach: Vec<Reach>,
    /// AI apps the user connected through OAuth sign-in.
    pub connected_apps: usize,
    /// The identity provider (`auth.providers` id) the user signs in with;
    /// absent for password users.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Disabled, by an admin or because their identity provider refused
    /// them: holds no working token.
    pub disabled: bool,
}

#[derive(Debug, Serialize)]
pub struct UsersResponse {
    /// "local" (users.json) or "external" (an identity provider).
    pub managed: &'static str,
    pub users: Vec<UserView>,
    /// Roles the catalog's permissions grant (plus `admin`), for suggestions;
    /// a user's role outside this list unlocks nothing.
    pub known_roles: Vec<String>,
    pub min_password_length: usize,
}

/// What `claims` may do on each service, by the same checks as the proxy.
/// Public services are left out: anyone can use them.
pub fn reach(catalog: &ServiceCatalog, claims: &Claims) -> Vec<Reach> {
    let mut out = Vec::new();
    let mut names: Vec<&String> = catalog.services.keys().collect();
    names.sort();
    for name in names {
        let service = &catalog.services[name];
        if service.public {
            continue;
        }
        let mut keys: BTreeSet<&String> = service.permissions.keys().collect();
        for by_org in service.tenant_permissions.iter().flat_map(|m| m.values()) {
            keys.extend(by_org.keys());
        }
        let operations: Vec<String> = keys
            .into_iter()
            .filter(|k| !k.starts_with("tool:"))
            .filter(|op| authorize(service, claims, op).is_ok())
            .cloned()
            .collect();
        let is_mcp = service
            .interface
            .as_ref()
            .is_some_and(|i| i.r#type == InterfaceType::Mcp);
        let tools = (is_mcp && service.tools.is_some()).then(|| {
            service
                .tools
                .as_ref()
                .map(|pins| {
                    pins.approved
                        .keys()
                        .filter(|t| may_call(name, service, claims, t))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        });
        if operations.is_empty() && tools.as_ref().is_none_or(Vec::is_empty) {
            continue;
        }
        out.push(Reach {
            service: name.clone(),
            operations,
            tools,
        });
    }
    out
}

pub fn known_roles(catalog: &ServiceCatalog, store: &UserStore) -> Vec<String> {
    let mut roles: BTreeSet<String> = BTreeSet::from([ADMIN_ROLE.to_string()]);
    for service in catalog.services.values() {
        roles.extend(service.permissions.values().flatten().cloned());
        for by_org in service.tenant_permissions.iter().flat_map(|m| m.values()) {
            roles.extend(by_org.values().flatten().cloned());
        }
    }
    // Users' own roles are left out on purpose: a typo someone already holds
    // must not look like a real role.
    let _ = store;
    roles.into_iter().collect()
}

/// `GET /admin/users`: every user (never a password hash), what each can
/// reach, and role suggestions.
pub async fn list_users(
    State(state): State<Arc<AppState>>,
) -> Result<Json<UsersResponse>, HttpError> {
    if require_local_users(&state).is_err() {
        return Ok(Json(UsersResponse {
            managed: "external",
            users: Vec::new(),
            known_roles: Vec::new(),
            min_password_length: MIN_PASSWORD_LEN,
        }));
    }
    let store = UserStore::load(&state.users_file).map_err(to_http_error)?;
    let catalog = state.catalog.load();
    let connections = state
        .oauth
        .get()
        .map(|o| o.grants.list(None))
        .unwrap_or_default();
    let mut users: Vec<UserView> = store
        .users
        .iter()
        .map(|(username, user)| {
            let claims = Claims {
                sub: username.clone(),
                org_id: Some(user.org_id.clone()),
                roles: user.roles.clone(),
                ..Default::default()
            };
            UserView {
                username: username.clone(),
                roles: user.roles.clone(),
                org_id: user.org_id.clone(),
                is_admin: user.roles.iter().any(|r| r == ADMIN_ROLE),
                can_reach: reach(&catalog, &claims),
                connected_apps: connections.iter().filter(|c| c.user == *username).count(),
                provider: user.idp.as_ref().map(|l| l.provider.clone()),
                disabled: user.is_disabled(),
            }
        })
        .collect();
    users.sort_by(|a, b| a.username.cmp(&b.username));
    Ok(Json(UsersResponse {
        managed: "local",
        known_roles: known_roles(&catalog, &store),
        users,
        min_password_length: MIN_PASSWORD_LEN,
    }))
}

fn access_change_error(e: AccessChangeError) -> axum::response::Response {
    use axum::response::IntoResponse;
    let (status, body) = match e {
        AccessChangeError::NotFound => (StatusCode::NOT_FOUND, json!({"error": "no such user"})),
        AccessChangeError::LastAdmin => (
            StatusCode::CONFLICT,
            json!({"error": "this is the last enabled admin; make someone else admin first"}),
        ),
        AccessChangeError::Unavailable(error) => {
            tracing::error!("users file: {error}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "the users file could not be read or written; nothing changed"}),
            )
        }
        AccessChangeError::NotSaved {
            change,
            error,
            user_found,
        } => {
            tracing::error!(user = %change.user, "disable not saved: {error}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({
                    "error": "the user is disabled and their tokens revoked until the gateway restarts, but the users file was not written; retry",
                    "saved": false,
                    "user_found": user_found,
                    "change": change,
                }),
            )
        }
    };
    (status, Json(body)).into_response()
}

/// `POST /admin/users/<name>/disable`: the user can no longer sign in, and
/// every token they hold stops working now ([`AppState::disable_user`]).
pub async fn disable_user(
    State(state): State<Arc<AppState>>,
    caller: Option<Extension<Claims>>,
    Path(username): Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // The name is not validated: an account from before the rules, such as
    // one with a colon, must stay possible to stop.
    if let Err(e) = require_local_users(&state) {
        return e.into_response();
    }
    let by = caller.as_ref().map(|c| c.sub.clone()).unwrap_or_default();
    if by == username {
        return (
            StatusCode::CONFLICT,
            "you cannot disable yourself; ask another admin".to_string(),
        )
            .into_response();
    }
    match state.disable_user(&username, &by).await {
        Ok(change) => Json(change).into_response(),
        Err(e) => access_change_error(e),
    }
}

/// `POST /admin/users/<name>/enable`: the user can sign in again; tokens
/// from before the disable stay refused ([`AppState::enable_user`]).
pub async fn enable_user(
    State(state): State<Arc<AppState>>,
    caller: Option<Extension<Claims>>,
    Path(username): Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // The name is not validated: what could be disabled can be enabled.
    if let Err(e) = require_local_users(&state) {
        return e.into_response();
    }
    let by = caller.as_ref().map(|c| c.sub.clone()).unwrap_or_default();
    match state.enable_user(&username, &by).await {
        Ok(change) => Json(change).into_response(),
        Err(e) => access_change_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_already_exists_to_conflict() {
        let (status, _) = to_http_error(UserStoreError::AlreadyExists("dicky".into()));
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[test]
    fn maps_not_found_to_404() {
        let (status, _) = to_http_error(UserStoreError::NotFound("ghost".into()));
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn maps_hash_and_io_errors_to_500() {
        let (status, _) = to_http_error(UserStoreError::Hash("boom".into()));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let (status, _) = to_http_error(UserStoreError::Io("boom".into()));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn checks_names_passwords_and_roles() {
        assert!(validate_username("siti.rahman@finance").is_ok());
        assert!(validate_username("").is_err());
        assert!(validate_username("../etc").is_err());
        assert!(validate_username("a b").is_err());
        assert!(validate_password("short").is_err());
        assert!(validate_password("long-enough").is_ok());
        assert_eq!(
            normalize_roles(vec![
                " analyst ".into(),
                "".into(),
                "analyst".into(),
                "admin".into()
            ])
            .unwrap(),
            ["analyst", "admin"]
        );
        assert!(normalize_roles(vec!["a,b".into()]).is_err());
    }

    // @lat: [[users#Can reach]]
    #[test]
    fn reach_lists_operations_and_tools_the_roles_unlock() {
        let catalog: ServiceCatalog = serde_json::from_value(json!({
            "version": 1,
            "machines": {},
            "services": {
                "finance-db": {
                    "placement": { "type": "vm", "ip": "x", "port": 1 },
                    "container": { "image": "x" },
                    "interface": { "type": "mcp" },
                    "permissions": { "read": ["analyst"], "add": ["analyst"], "delete": ["admin"],
                                     "tool:delete_invoice": ["admin"] },
                    "tools": { "approved": { "search_invoices": "a", "delete_invoice": "b" } }
                },
                "hr": {
                    "placement": { "type": "vm", "ip": "x", "port": 1 },
                    "container": { "image": "x" },
                    "permissions": { "read": ["hr"] }
                },
                "status": {
                    "placement": { "type": "vm", "ip": "x", "port": 1 },
                    "container": { "image": "x" },
                    "public": true
                }
            }
        }))
        .unwrap();
        let analyst = Claims {
            sub: "siti".into(),
            roles: vec!["analyst".into()],
            ..Default::default()
        };
        assert_eq!(
            reach(&catalog, &analyst),
            vec![Reach {
                service: "finance-db".into(),
                operations: vec!["add".into(), "read".into()],
                tools: Some(vec!["search_invoices".into()]),
            }]
        );
        let store = UserStore::default();
        assert_eq!(known_roles(&catalog, &store), ["admin", "analyst", "hr"]);
    }
}

/// What the console's "Connect ChatGPT or Claude" card shows.
#[derive(Debug, Serialize)]
pub struct ServerInfo {
    pub version: &'static str,
    /// The tool hub's address as an MCP client must use it: from the OAuth
    /// issuer (`https://<domain>` with built-in HTTPS) or, without one, from
    /// the request's forwarded headers.
    pub hub_url: String,
    /// Connectors in ChatGPT and Claude need HTTPS.
    pub https: bool,
    /// Amoeba's own sign-in for connectors is on.
    pub oauth: bool,
}

/// `GET /admin/server`.
// @lat: [[gateway#Gateway#Built-in HTTPS#Connect card]]
pub async fn server_info(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Json<ServerInfo> {
    let hub_url = format!(
        "{}{}",
        state.public_origin(&headers),
        crate::routing::hub::HUB_PATH
    );
    Json(ServerInfo {
        version: env!("CARGO_PKG_VERSION"),
        https: hub_url.starts_with("https://"),
        oauth: state.oauth.get().is_some(),
        hub_url,
    })
}
