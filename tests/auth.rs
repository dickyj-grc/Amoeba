//! End-to-end tests for local username/password login and token revocation.

use amoeba::auth::jwt::local_engine_with_revocation;
use amoeba::auth::middleware::{require_admin_role, unified_auth_middleware};
use amoeba::auth::revocation::RevocationStore;
use amoeba::auth::users::UserStore;
use amoeba::routing::admin::update_user;
use amoeba::routing::auth::{issue_mcp_token, list_mcp_tokens, login, revoke, revoke_mcp_token};
use amoeba::state::AppState;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
    middleware,
    routing::post,
};
use serde_json::json;
use tower::ServiceExt;

const JWT_SECRET: &str = "test-auth-secret";

fn temp_users_file(label: &str) -> String {
    std::env::temp_dir()
        .join(format!(
            "amoeba-auth-test-{}-{label}.json",
            std::process::id()
        ))
        .to_str()
        .unwrap()
        .to_string()
}

fn seed_user(path: &str) {
    let mut store = UserStore::default();
    store
        .add_user(
            "dicky",
            "hunter2",
            vec!["admin".into(), "analyst".into()],
            "org_hq".into(),
        )
        .unwrap();
    store
        .add_user("ana", "hunter22", vec!["analyst".into()], "org_hq".into())
        .unwrap();
    store.save(path).unwrap();
}

fn build_app(users_file: &str) -> Router {
    let revocation_store = RevocationStore::new();
    let jwt_engine = std::sync::Arc::new(local_engine_with_revocation(
        JWT_SECRET,
        revocation_store.clone(),
    ));
    let state = AppState::new(
        "/nonexistent/services.json",
        users_file,
        jwt_engine,
        Some(revocation_store),
    );

    // Mirrors src/main.rs: /auth routes need a token, not the admin role.
    let signed_in = Router::new()
        .route("/revoke", post(revoke))
        .route("/mcp-token", post(issue_mcp_token))
        .route("/mcp-tokens", axum::routing::get(list_mcp_tokens))
        .route("/mcp-tokens/:jti", axum::routing::delete(revoke_mcp_token))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            unified_auth_middleware,
        ));
    let admin = Router::new()
        .route("/admin/users/:username", axum::routing::patch(update_user))
        .route_layer(middleware::from_fn(require_admin_role))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            unified_auth_middleware,
        ));

    Router::new()
        .route("/login", post(login))
        .merge(signed_in)
        .merge(admin)
        .with_state(state)
}

fn json_request(
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: serde_json::Value,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(t) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {t}"));
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

#[tokio::test]
async fn login_with_valid_credentials_returns_token() {
    let path = temp_users_file("login-ok");
    seed_user(&path);

    let app = build_app(&path);
    let req = json_request(
        "POST",
        "/login",
        None,
        json!({"username": "dicky", "password": "hunter2"}),
    );

    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(payload["token"].as_str().unwrap().starts_with("eyJ"));
    assert!(payload["expires_at"].as_u64().unwrap() > 0);

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn login_with_invalid_password_returns_unauthorized() {
    let path = temp_users_file("login-bad-password");
    seed_user(&path);

    let app = build_app(&path);
    let req = json_request(
        "POST",
        "/login",
        None,
        json!({"username": "dicky", "password": "wrong-password"}),
    );

    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn login_with_unknown_user_returns_unauthorized() {
    let path = temp_users_file("login-unknown-user");
    seed_user(&path);

    let app = build_app(&path);
    let req = json_request(
        "POST",
        "/login",
        None,
        json!({"username": "ghost", "password": "hunter2"}),
    );

    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn admin_can_revoke_a_token() {
    let path = temp_users_file("revoke-ok");
    seed_user(&path);

    let app = build_app(&path);

    // 1. Log in to get a token.
    let login_res = app
        .clone()
        .oneshot(json_request(
            "POST",
            "/login",
            None,
            json!({"username": "dicky", "password": "hunter2"}),
        ))
        .await
        .unwrap();
    assert_eq!(login_res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(login_res.into_body(), usize::MAX)
        .await
        .unwrap();
    let login_payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let token = login_payload["token"].as_str().unwrap().to_string();

    // 2. Revoke it using the same token (user has admin role).
    let revoke_res = app
        .clone()
        .oneshot(json_request("POST", "/revoke", Some(&token), json!({})))
        .await
        .unwrap();
    assert_eq!(revoke_res.status(), StatusCode::NO_CONTENT);

    // 3. Re-using the token against the auth middleware now fails.
    let reuse_res = app
        .oneshot(json_request("POST", "/revoke", Some(&token), json!({})))
        .await
        .unwrap();
    assert_eq!(reuse_res.status(), StatusCode::UNAUTHORIZED);

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn non_admin_cannot_revoke_a_token() {
    let path = temp_users_file("revoke-non-admin");
    let mut store = UserStore::default();
    store
        .add_user("viewer", "hunter2", vec!["viewer".into()], "org_hq".into())
        .unwrap();
    store.save(&path).unwrap();

    let app = build_app(&path);

    let login_res = app
        .clone()
        .oneshot(json_request(
            "POST",
            "/login",
            None,
            json!({"username": "viewer", "password": "hunter2"}),
        ))
        .await
        .unwrap();
    let body = axum::body::to_bytes(login_res.into_body(), usize::MAX)
        .await
        .unwrap();
    let login_payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let token = login_payload["token"].as_str().unwrap().to_string();

    let revoke_res = app
        .oneshot(json_request("POST", "/revoke", Some(&token), json!({})))
        .await
        .unwrap();
    assert_eq!(revoke_res.status(), StatusCode::FORBIDDEN);

    std::fs::remove_file(&path).ok();
}

async fn sign_in(app: &Router, user: &str, password: &str) -> String {
    let res = app
        .clone()
        .oneshot(json_request(
            "POST",
            "/login",
            None,
            json!({"username": user, "password": password}),
        ))
        .await
        .unwrap();
    body_json(res).await["token"].as_str().unwrap().to_string()
}

async fn body_json(res: axum::response::Response) -> serde_json::Value {
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null)
}

async fn mint(
    app: &Router,
    token: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let res = app
        .clone()
        .oneshot(json_request("POST", "/mcp-token", Some(token), body))
        .await
        .unwrap();
    (res.status(), body_json(res).await)
}

const DAY: u64 = 24 * 60 * 60;

// @lat: [[gateway#Personal tokens]]
#[tokio::test]
async fn every_user_gets_a_use_token_that_cannot_use_the_admin_api() {
    let path = temp_users_file("use-token");
    seed_user(&path);
    let app = build_app(&path);

    // A non-admin user may make one; it carries their roles.
    let ana = sign_in(&app, "ana", "hunter22").await;
    let (status, issued) = mint(&app, &ana, json!({"ttl_seconds": 30 * DAY})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(issued["kind"], "use");
    assert_eq!(issued["roles"], json!(["analyst"]));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let exp = issued["expires_at"].as_u64().unwrap();
    assert!(exp.abs_diff(now + 30 * DAY) <= 5);

    // An admin's everyday token keeps `admin`, so apps that grant `admin`
    // answer to it, but the admin API refuses it.
    let dicky = sign_in(&app, "dicky", "hunter2").await;
    let (_, issued) = mint(&app, &dicky, json!({"ttl_seconds": 30 * DAY})).await;
    assert_eq!(issued["roles"], json!(["admin", "analyst"]));
    let admin_use = issued["token"].as_str().unwrap().to_string();
    let res = app
        .clone()
        .oneshot(json_request(
            "PATCH",
            "/admin/users/ana",
            Some(&admin_use),
            json!({"roles": ["viewer"]}),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let res = app
        .clone()
        .oneshot(json_request(
            "GET",
            "/mcp-tokens?all=true",
            Some(&admin_use),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    // The same admin's sign-in still works there.
    let res = app
        .clone()
        .oneshot(json_request(
            "GET",
            "/mcp-tokens?all=true",
            Some(&dicky),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Never-expiring or over a year is refused.
    for ttl in [0, 367 * DAY] {
        let (status, _) = mint(&app, &ana, json!({"ttl_seconds": ttl})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "ttl {ttl}");
    }

    // A personal token cannot mint another token.
    let use_token = issued["token"].as_str().unwrap().to_string();
    let (status, _) = mint(&app, &use_token, json!({"ttl_seconds": DAY})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    std::fs::remove_file(&path).ok();
}

// @lat: [[gateway#Personal tokens#Full admin tokens]]
#[tokio::test]
async fn deploy_and_full_admin_tokens_are_chosen_on_purpose() {
    let path = temp_users_file("kinds");
    seed_user(&path);
    let app = build_app(&path);
    let ana = sign_in(&app, "ana", "hunter22").await;
    let dicky = sign_in(&app, "dicky", "hunter2").await;

    // Only admins (or deployers) get deploy tokens; only admins full ones.
    for kind in ["deploy", "admin"] {
        let (status, _) = mint(&app, &ana, json!({"ttl_seconds": DAY, "kind": kind})).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{kind}");
    }
    let (status, deploy) = mint(
        &app,
        &dicky,
        json!({"ttl_seconds": 90 * DAY, "kind": "deploy"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deploy["roles"], json!(["deployer"]));
    let (status, _) = mint(
        &app,
        &dicky,
        json!({"ttl_seconds": 91 * DAY, "kind": "deploy"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A full admin token lasts at most 30 days and keeps every role.
    let (status, _) = mint(
        &app,
        &dicky,
        json!({"ttl_seconds": 31 * DAY, "kind": "admin"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, full) = mint(
        &app,
        &dicky,
        json!({"ttl_seconds": 30 * DAY, "kind": "admin"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(full["roles"], json!(["admin", "analyst"]));
    std::fs::remove_file(&path).ok();
}

// @lat: [[gateway#Personal tokens#List and revoke]]
#[tokio::test]
async fn personal_tokens_are_listed_revoked_and_end_with_role_changes() {
    let path = temp_users_file("revoke-personal");
    seed_user(&path);
    let app = build_app(&path);
    let ana = sign_in(&app, "ana", "hunter22").await;
    let dicky = sign_in(&app, "dicky", "hunter2").await;
    let (_, first) = mint(&app, &ana, json!({"ttl_seconds": DAY, "label": "laptop"})).await;
    let (_, second) = mint(&app, &ana, json!({"ttl_seconds": DAY})).await;
    let works = |token: String| {
        let app = app.clone();
        async move {
            app.oneshot(json_request(
                "GET",
                "/mcp-tokens",
                Some(&token),
                json!(null),
            ))
            .await
            .unwrap()
            .status()
        }
    };

    // Ana lists her own; she cannot list everyone's.
    let res = app
        .clone()
        .oneshot(json_request("GET", "/mcp-tokens", Some(&ana), json!(null)))
        .await
        .unwrap();
    let listed = body_json(res).await;
    assert_eq!(listed.as_array().unwrap().len(), 2);
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["label"] == "laptop")
    );
    assert!(
        listed.to_string().find("eyJ").is_none(),
        "never the token itself"
    );
    let res = app
        .clone()
        .oneshot(json_request(
            "GET",
            "/mcp-tokens?all=true",
            Some(&ana),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // Revoking one ends it at once.
    let jti = first["jti"].as_str().unwrap();
    let res = app
        .clone()
        .oneshot(json_request(
            "DELETE",
            &format!("/mcp-tokens/{jti}"),
            Some(&ana),
            json!(null),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        works(first["token"].as_str().unwrap().into()).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        works(second["token"].as_str().unwrap().into()).await,
        StatusCode::OK
    );

    // New roles end the rest, so no token keeps the old rights.
    let res = app
        .clone()
        .oneshot(json_request(
            "PATCH",
            "/admin/users/ana",
            Some(&dicky),
            json!({"roles": ["viewer"]}),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        works(second["token"].as_str().unwrap().into()).await,
        StatusCode::UNAUTHORIZED
    );
    std::fs::remove_file(&path).ok();
}
