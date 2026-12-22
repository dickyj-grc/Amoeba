//! End-to-end tests for per-service access control: services default to requiring
//! a JWT + matching role, and can opt out entirely via "public": true.

use amoeba::apps::state::AppLifecycleState;
use amoeba::auth::jwt::local_engine;
use amoeba::routing::proxy::proxy_handler;
use amoeba::state::AppState;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
    routing::any,
};
use jsonwebtoken::{EncodingKey, Header, encode};
use serde::Serialize;
use serde_json::{Value, json};
use tower::ServiceExt;

const JWT_SECRET: &str = "test-proxy-access-secret";

#[derive(Serialize)]
struct TestClaims {
    sub: String,
    org_id: Option<String>,
    roles: Vec<String>,
    exp: usize,
    jti: String,
}

fn token_for(org: Option<&str>, roles: &[&str]) -> String {
    let claims = TestClaims {
        sub: "tester".into(),
        org_id: org.map(str::to_string),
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

fn temp_services_file(label: &str) -> String {
    std::env::temp_dir()
        .join(format!(
            "amoeba-proxy-access-test-{}-{label}.json",
            std::process::id()
        ))
        .to_str()
        .unwrap()
        .to_string()
}

/// Writes a single-service catalog. `image: "does-not-exist-in-this-test"`
/// means the container driver's cold-boot always fails (no such local image),
/// so a request that gets *past* auth deterministically fails at the
/// driver-boot-check with 503 rather than needing a real backend.
fn write_catalog(path: &str, service: Value) {
    let catalog = json!({
        "version": 1,
        "machines": { "local": { "type": "vm", "drivers": ["docker"], "resources": {} } },
        "services": { "svc": service }
    });
    std::fs::write(path, catalog.to_string()).unwrap();
}

fn container_service(extra: Value) -> Value {
    let mut base = json!({
        "placement": { "type": "vm", "ip": "127.0.0.1", "port": 1, "cooldown_seconds": 120 },
        "container": { "image": "does-not-exist-in-this-test" }
    });
    merge(&mut base, extra);
    base
}

fn merge(base: &mut Value, extra: Value) {
    if let Value::Object(extra_map) = extra {
        let base_map = base.as_object_mut().unwrap();
        for (k, v) in extra_map {
            base_map.insert(k, v);
        }
    }
}

fn build_app(services_file: &str) -> Router {
    // No real driver call should ever succeed against "does-not-exist-in-this-test",
    // but keep the readiness-poll budget tiny as a defensive bound anyway.
    unsafe { std::env::set_var("AMOEBA_READINESS_TIMEOUT_MS", "200") };

    let jwt_engine = std::sync::Arc::new(local_engine(JWT_SECRET));
    let state = AppState::new(services_file, "/nonexistent/users.json", jwt_engine, None);

    // These tests exercise access control, not the install-time readiness probe.
    // Mark the catalog service as ready so requests reach auth/ACL checks.
    state.set_app_state("svc", std::sync::Arc::new(AppLifecycleState::ready()));

    Router::new()
        .route("/v1/:service_name/*subpath", any(proxy_handler))
        .with_state(state)
}

fn get_request(uri: &str, token: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(t) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {t}"));
    }
    builder.body(Body::empty()).unwrap()
}

fn token_with_roles(roles: &[&str]) -> String {
    token_for(None, roles)
}

fn rejection_reason(res: axum::response::Response) -> Option<String> {
    res.headers()
        .get("x-amoeba-rejection-reason")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

// @lat: [[access-catalog#Per-role upstream credentials]]
#[tokio::test]
async fn external_service_without_placement_fails_closed_before_connecting() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("services.json");
    let path = file.to_str().unwrap();
    // Registration permits referencing a secret that is not present yet.
    // Network access must never occur when the role or its secret is missing.
    write_catalog(
        path,
        json!({
            "external": {
                "url": "https://8.8.8.8",
                "credentials": [{"role":"writer","secret":"MISSING"}]
            },
            "permissions": {"read": ["reader", "writer"]}
        }),
    );
    let app = build_app(path);
    for (role, status, reason) in [
        (
            "reader",
            StatusCode::FORBIDDEN,
            "external-role-credential-required",
        ),
        (
            "writer",
            StatusCode::SERVICE_UNAVAILABLE,
            "external-secret-unavailable",
        ),
    ] {
        let token = token_with_roles(&[role]);
        let response = app
            .clone()
            .oneshot(get_request("/v1/svc/records", Some(&token)))
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(rejection_reason(response).as_deref(), Some(reason));
    }
}
#[tokio::test]
async fn private_service_without_token_is_unauthorized() {
    let path = temp_services_file("private-no-token");
    write_catalog(
        &path,
        container_service(json!({ "permissions": {"read": ["admin"]} })),
    );

    let app = build_app(&path);
    let res = app
        .oneshot(get_request("/v1/svc/health", None))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn private_service_with_no_permissions_specified_fails_closed() {
    // "permissions" omitted entirely -> defaults to {} -> every role check fails ->
    // still requires a valid token, but denies everyone with 403, never lets the
    // request through unauthenticated.
    let path = temp_services_file("private-no-permissions");
    write_catalog(&path, container_service(json!({})));

    let app = build_app(&path);
    let token = token_with_roles(&["admin"]);
    let res = app
        .oneshot(get_request("/v1/svc/health", Some(&token)))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn private_service_with_matching_role_proceeds_past_auth() {
    let path = temp_services_file("private-matching-role");
    write_catalog(
        &path,
        container_service(json!({ "permissions": {"read": ["admin"]} })),
    );

    let app = build_app(&path);
    let token = token_with_roles(&["admin"]);
    let res = app
        .oneshot(get_request("/v1/svc/health", Some(&token)))
        .await
        .unwrap();
    // Auth + ACL both passed; the only remaining failure is the driver-boot-check
    // (no such local image), proving we got all the way through the access-control
    // checks and reached the point where Amoeba tries to actually start the service.
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn public_service_without_token_skips_auth_entirely() {
    let path = temp_services_file("public-no-token");
    write_catalog(&path, container_service(json!({ "public": true })));

    let app = build_app(&path);
    let res = app
        .oneshot(get_request("/v1/svc/health", None))
        .await
        .unwrap();
    // Not 401: no token was required at all. The driver-boot-check failure (no
    // such local image) is the only reason this isn't a 2xx.
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn public_service_ignores_permissions_even_if_present() {
    let path = temp_services_file("public-with-permissions");
    write_catalog(
        &path,
        container_service(json!({ "public": true, "permissions": {"read": ["admin"]} })),
    );

    let app = build_app(&path);
    // No token, and no role could ever match "admin" anyway -- public still wins.
    let res = app
        .oneshot(get_request("/v1/svc/health", None))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn unknown_service_is_not_found_regardless_of_auth() {
    let path = temp_services_file("unknown-service");
    write_catalog(&path, container_service(json!({ "public": true })));

    let app = build_app(&path);
    let res = app
        .oneshot(get_request("/v1/does-not-exist/health", None))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn single_tenant_service_rejects_a_different_org() {
    let path = temp_services_file("single-tenant");
    write_catalog(
        &path,
        container_service(json!({
            "tenant": "org_client_alpha",
            "permissions": {"read": ["analyst"]}
        })),
    );

    let app = build_app(&path);
    let token = token_for(Some("org_client_beta"), &["analyst"]);
    let res = app
        .oneshot(get_request("/v1/svc/health", Some(&token)))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert_eq!(rejection_reason(res).as_deref(), Some("tenant"));

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn single_tenant_service_allows_the_bound_org() {
    let path = temp_services_file("single-tenant-ok");
    write_catalog(
        &path,
        container_service(json!({
            "tenant": "org_client_alpha",
            "permissions": {"read": ["analyst"]}
        })),
    );

    let app = build_app(&path);
    let token = token_for(Some("org_client_alpha"), &["analyst"]);
    let res = app
        .oneshot(get_request("/v1/svc/health", Some(&token)))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn multi_tenant_service_uses_each_orgs_permissions() {
    let path = temp_services_file("multi-tenant");
    write_catalog(
        &path,
        container_service(json!({
            "tenant_permissions": {
                "org_client_alpha": {"read": ["viewer"], "add": ["analyst"]},
                "org_client_beta": {"read": ["analyst"]}
            }
        })),
    );

    let app = build_app(&path);
    let viewer = token_for(Some("org_client_beta"), &["viewer"]);
    let res = app
        .oneshot(get_request("/v1/svc/health", Some(&viewer)))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert_eq!(rejection_reason(res).as_deref(), Some("role"));

    let app = build_app(&path);
    let analyst = token_for(Some("org_client_beta"), &["analyst"]);
    let res = app
        .oneshot(get_request("/v1/svc/health", Some(&analyst)))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);

    let app = build_app(&path);
    let admin = token_for(Some("org_client_beta"), &["admin"]);
    let res = app
        .oneshot(get_request("/v1/svc/health", Some(&admin)))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert_eq!(rejection_reason(res).as_deref(), Some("role"));

    std::fs::remove_file(&path).ok();
}

#[tokio::test]
async fn catalog_rejects_both_access_forms() {
    let path = temp_services_file("both-forms");
    write_catalog(
        &path,
        container_service(json!({
            "tenant": "org_client_alpha",
            "tenant_permissions": {"org_client_alpha": {"read": ["analyst"]}}
        })),
    );
    assert!(amoeba::config::watcher::load_catalog(&path).is_err());
    std::fs::remove_file(&path).ok();
}

// @lat: [[gateway#Service status#Not ready names the port]]
#[tokio::test]
async fn a_failed_app_answers_503_with_the_reason_in_the_body() {
    use amoeba::apps::state::LifecycleStatus;

    let path = temp_services_file("failed-app");
    write_catalog(&path, container_service(json!({ "public": true })));
    // Not build_app, which marks the service ready: here its probe failed.
    let failed = AppLifecycleState::installed();
    failed.transition(
        LifecycleStatus::Error,
        Some("nothing answered on port 8080".into()),
    );
    let jwt_engine = std::sync::Arc::new(local_engine(JWT_SECRET));
    let state = AppState::new(&path, "/nonexistent/users.json", jwt_engine, None);
    state.set_app_state("svc", std::sync::Arc::new(failed));
    let app = Router::new()
        .route("/v1/:service_name/*subpath", any(proxy_handler))
        .with_state(state);

    let res = app
        .oneshot(get_request("/v1/svc/health", None))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        res.headers()
            .get("x-amoeba-rejection-reason")
            .and_then(|v| v.to_str().ok()),
        Some("app-error")
    );
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&body),
        "app 'svc' failed to start: nothing answered on port 8080"
    );

    std::fs::remove_file(&path).ok();
}
