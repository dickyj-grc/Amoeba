//! End-to-end tests for the /admin/users API: proves both the CRUD behavior
//! and the access control (valid admin JWT required) actually work together.

use amoeba::auth::jwt::local_engine;
use amoeba::auth::middleware::{require_admin_role, unified_auth_middleware};
use amoeba::auth::users::UserStore;
use amoeba::routing::admin::{create_user, delete_user, list_users, update_user};
use amoeba::routing::proxy::proxy_handler;
use amoeba::state::AppState;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
    middleware,
    routing::{any, post},
};
use jsonwebtoken::{EncodingKey, Header, encode};
use serde::Serialize;
use serde_json::json;
use tower::ServiceExt;

const JWT_SECRET: &str = "test-admin-api-secret";

#[derive(Serialize)]
struct TestClaims {
    sub: String,
    org_id: Option<String>,
    roles: Vec<String>,
    exp: usize,
    jti: String,
}

fn token_with_roles(roles: &[&str]) -> String {
    let claims = TestClaims {
        sub: "tester".into(),
        org_id: None,
        roles: roles.iter().map(|r| r.to_string()).collect(),
        exp: 9_999_999_999,
        jti: "test-jti".into(),
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(JWT_SECRET.as_bytes()).unwrap(),
    )
    .unwrap()
}

fn temp_users_file(label: &str) -> String {
    std::env::temp_dir()
        .join(format!(
            "amoeba-admin-api-test-{}-{label}.json",
            std::process::id()
        ))
        .to_str()
        .unwrap()
        .to_string()
}

fn build_app(users_file: &str) -> Router {
    let jwt_engine = std::sync::Arc::new(local_engine(JWT_SECRET));
    let state = AppState::new("/nonexistent/services.json", users_file, jwt_engine, None);

    let admin_routes = Router::new()
        .route("/users", post(create_user).get(list_users))
        .route(
            "/users/:username",
            axum::routing::patch(update_user).delete(delete_user),
        )
        .route_layer(middleware::from_fn(require_admin_role));

    Router::new()
        .route("/v1/:service_name/*subpath", any(proxy_handler))
        .nest("/admin", admin_routes)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            unified_auth_middleware,
        ))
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
async fn rejects_admin_requests_without_a_token() {
    let path = temp_users_file("no-token");
    let app = build_app(&path);

    let req = json_request(
        "POST",
        "/admin/users",
        None,
        json!({"username": "x", "password": "y", "roles": ["viewer"], "org_id": "org"}),
    );

    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn rejects_admin_requests_from_non_admin_roles() {
    let path = temp_users_file("non-admin");
    let app = build_app(&path);
    let token = token_with_roles(&["viewer"]);

    let req = json_request(
        "POST",
        "/admin/users",
        Some(&token),
        json!({"username": "x", "password": "y", "roles": ["viewer"], "org_id": "org"}),
    );

    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn admin_can_create_a_user() {
    let path = temp_users_file("create");
    let app = build_app(&path);
    let token = token_with_roles(&["admin"]);

    let req = json_request(
        "POST",
        "/admin/users",
        Some(&token),
        json!({"username": "newuser", "password": "hunter2-long", "roles": ["viewer"], "org_id": "org1"}),
    );

    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);

    let saved = UserStore::load(&path).unwrap();
    let user = saved.users.get("newuser").expect("user was persisted");
    assert_eq!(user.roles, vec!["viewer".to_string()]);
    assert_eq!(user.org_id, "org1");

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn creating_a_duplicate_user_returns_conflict() {
    let path = temp_users_file("duplicate");
    let token = token_with_roles(&["admin"]);
    let payload = json!({"username": "dupe", "password": "hunter2-long", "roles": ["viewer"], "org_id": "org1"});

    let app = build_app(&path);
    let first = app
        .oneshot(json_request(
            "POST",
            "/admin/users",
            Some(&token),
            payload.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::CREATED);

    let app = build_app(&path);
    let second = app
        .oneshot(json_request("POST", "/admin/users", Some(&token), payload))
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::CONFLICT);

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn admin_can_update_a_users_roles_and_password() {
    let path = temp_users_file("update");
    let token = token_with_roles(&["admin"]);

    // Seed a user directly via the store so this test isolates the update path.
    let mut store = UserStore::default();
    store
        .add_user(
            "dicky",
            "old-password",
            vec!["viewer".into()],
            "org_hq".into(),
        )
        .unwrap();
    store.save(&path).unwrap();
    let old_hash = UserStore::load(&path)
        .unwrap()
        .users
        .get("dicky")
        .unwrap()
        .password_hash
        .clone();

    let app = build_app(&path);
    let req = json_request(
        "PATCH",
        "/admin/users/dicky",
        Some(&token),
        json!({"password": "new-password", "roles": ["admin", "analyst"]}),
    );
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let updated = UserStore::load(&path).unwrap();
    let user = updated.users.get("dicky").unwrap();
    assert_eq!(user.roles, vec!["admin".to_string(), "analyst".to_string()]);
    assert_ne!(user.password_hash, old_hash);
    assert_eq!(user.org_id, "org_hq"); // untouched field stays as-is

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn updating_an_unknown_user_returns_not_found() {
    let path = temp_users_file("update-missing");
    let app = build_app(&path);
    let token = token_with_roles(&["admin"]);

    let req = json_request(
        "PATCH",
        "/admin/users/ghost",
        Some(&token),
        json!({"roles": ["viewer"]}),
    );
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn update_with_no_fields_returns_bad_request() {
    let path = temp_users_file("update-empty");
    let app = build_app(&path);
    let token = token_with_roles(&["admin"]);

    let req = json_request("PATCH", "/admin/users/dicky", Some(&token), json!({}));
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn admin_can_delete_a_user() {
    let path = temp_users_file("delete");
    let token = token_with_roles(&["admin"]);

    let mut store = UserStore::default();
    store
        .add_user("dicky", "hunter2", vec!["viewer".into()], "org_hq".into())
        .unwrap();
    store.save(&path).unwrap();

    let app = build_app(&path);
    let req = Request::builder()
        .method("DELETE")
        .uri("/admin/users/dicky")
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();

    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    let remaining = UserStore::load(&path).unwrap();
    assert!(!remaining.users.contains_key("dicky"));

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn deleting_an_unknown_user_returns_not_found() {
    let path = temp_users_file("delete-missing");
    let app = build_app(&path);
    let token = token_with_roles(&["admin"]);

    let req = Request::builder()
        .method("DELETE")
        .uri("/admin/users/ghost")
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();

    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

fn seed(path: &str, users: &[(&str, &[&str])]) {
    let mut store = UserStore::default();
    for (name, roles) in users {
        store
            .add_user(
                name,
                "a-long-password",
                roles.iter().map(|r| r.to_string()).collect(),
                "org_hq".into(),
            )
            .unwrap();
    }
    store.save(path).unwrap();
}

fn token_for(sub: &str, roles: &[&str]) -> String {
    let claims = TestClaims {
        sub: sub.into(),
        org_id: None,
        roles: roles.iter().map(|r| r.to_string()).collect(),
        exp: 9_999_999_999,
        jti: format!("jti-{sub}"),
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(JWT_SECRET.as_bytes()).unwrap(),
    )
    .unwrap()
}

async fn status_of(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: serde_json::Value,
) -> StatusCode {
    let req = json_request(method, uri, Some(token), body);
    app.clone().oneshot(req).await.unwrap().status()
}

// @lat: [[users#Listing]]
#[tokio::test]
async fn listing_users_never_shows_password_hashes() {
    let path = temp_users_file("list");
    seed(&path, &[("dicky", &["admin"]), ("siti", &["analyst"])]);
    let app = build_app(&path);
    let req = Request::builder()
        .uri("/admin/users")
        .header(
            AUTHORIZATION,
            format!("Bearer {}", token_with_roles(&["admin"])),
        )
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(!text.contains("argon2"), "{text}");
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["managed"], "local");
    assert_eq!(body["users"][0]["username"], "dicky");
    assert_eq!(body["users"][0]["is_admin"], true);
    assert_eq!(body["users"][1]["roles"], json!(["analyst"]));
    // Only roles services grant; with no services, just admin.
    assert_eq!(body["known_roles"], json!(["admin"]));

    // Non-admins cannot list.
    let req = Request::builder()
        .uri("/admin/users")
        .header(
            AUTHORIZATION,
            format!("Bearer {}", token_with_roles(&["analyst"])),
        )
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    std::fs::remove_file(&path).ok();
}

// @lat: [[users#Safety rules#The last admin stays]]
#[tokio::test]
async fn the_last_admin_cannot_be_deleted_or_demoted() {
    let path = temp_users_file("last-admin");
    seed(&path, &[("dicky", &["admin"]), ("siti", &["analyst"])]);
    let app = build_app(&path);
    let other_admin = token_for("ops-bot", &["admin"]);

    assert_eq!(
        status_of(
            &app,
            "DELETE",
            "/admin/users/dicky",
            &other_admin,
            json!(null)
        )
        .await,
        StatusCode::CONFLICT
    );
    assert_eq!(
        status_of(
            &app,
            "PATCH",
            "/admin/users/dicky",
            &other_admin,
            json!({"roles": ["analyst"]})
        )
        .await,
        StatusCode::CONFLICT
    );
    // With a second admin, demoting the first works.
    assert_eq!(
        status_of(
            &app,
            "PATCH",
            "/admin/users/siti",
            &other_admin,
            json!({"roles": ["analyst", "admin"]})
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        status_of(
            &app,
            "PATCH",
            "/admin/users/dicky",
            &other_admin,
            json!({"roles": ["analyst"]})
        )
        .await,
        StatusCode::OK
    );
    std::fs::remove_file(&path).ok();
}

// @lat: [[users#Safety rules#No self-lockout]]
#[tokio::test]
async fn admins_cannot_delete_or_demote_themselves() {
    let path = temp_users_file("self");
    seed(&path, &[("dicky", &["admin"]), ("siti", &["admin"])]);
    let app = build_app(&path);
    let dicky = token_for("dicky", &["admin"]);

    assert_eq!(
        status_of(&app, "DELETE", "/admin/users/dicky", &dicky, json!(null)).await,
        StatusCode::CONFLICT
    );
    assert_eq!(
        status_of(
            &app,
            "PATCH",
            "/admin/users/dicky",
            &dicky,
            json!({"roles": ["viewer"]})
        )
        .await,
        StatusCode::CONFLICT
    );
    // Changing one's own password is fine.
    assert_eq!(
        status_of(
            &app,
            "PATCH",
            "/admin/users/dicky",
            &dicky,
            json!({"password": "another-long-one"})
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        status_of(&app, "DELETE", "/admin/users/siti", &dicky, json!(null)).await,
        StatusCode::NO_CONTENT
    );
    std::fs::remove_file(&path).ok();
}

// @lat: [[users#Safety rules#Input checks]]
#[tokio::test]
async fn weak_passwords_bad_names_and_comma_roles_are_refused() {
    let path = temp_users_file("input");
    let app = build_app(&path);
    let admin = token_with_roles(&["admin"]);
    for body in [
        json!({"username": "siti", "password": "short", "roles": ["analyst"], "org_id": "org"}),
        json!({"username": "../x", "password": "a-long-password", "roles": [], "org_id": "org"}),
        // A `sub` with a colon is a service token's (`mcp:<app>`), never a user's.
        json!({"username": "mcp:reports", "password": "a-long-password", "roles": [], "org_id": "org"}),
        json!({"username": "si:ti", "password": "a-long-password", "roles": [], "org_id": "org"}),
        json!({"username": "siti", "password": "a-long-password", "roles": ["a,admin"], "org_id": "org"}),
        json!({"username": "siti", "password": "a-long-password", "roles": [], "org_id": " "}),
    ] {
        assert_eq!(
            status_of(&app, "POST", "/admin/users", &admin, body).await,
            StatusCode::BAD_REQUEST
        );
    }
    std::fs::remove_file(&path).ok();
}
