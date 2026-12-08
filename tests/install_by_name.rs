//! `POST /admin/by-name/preview` and `/admin/by-name/install` against a mock
//! MCP Registry and npm on localhost: no real network.

use amoeba::apps::by_name::PackageSources;
use amoeba::auth::jwt::local_engine;
use amoeba::auth::middleware::{require_deploy_access, unified_auth_middleware};
use amoeba::routing::apps_admin::{install_by_name, preview_by_name};
use amoeba::state::AppState;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, Uri, header::AUTHORIZATION},
    middleware,
    routing::post,
};
use jsonwebtoken::{EncodingKey, Header, encode};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;

const JWT_SECRET: &str = "test-install-by-name-secret";

#[derive(Serialize)]
struct TestClaims {
    sub: String,
    org_id: Option<String>,
    roles: Vec<String>,
    exp: usize,
    jti: String,
}

fn token(sub: &str, roles: &[&str]) -> String {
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

/// A mock registry that knows `io.github.acme/weather` (an npm package
/// with a required secret), and npm that knows its version.
async fn mock_sources() -> PackageSources {
    let app = Router::new().fallback(|uri: Uri| async move {
        let body = match uri.path() {
            "/v0/servers" if uri.query().unwrap_or("").contains("weather") => json!({
                "servers": [{
                    "server": {
                        "name": "io.github.acme/weather",
                        "description": "Weather forecasts.",
                        "version": "2.0.0",
                        "packages": [{
                            "registryType": "npm",
                            "identifier": "@acme/weather-mcp",
                            "version": "2.0.1",
                            "transport": {"type": "stdio"},
                            "environmentVariables": [
                                {"name": "WEATHER_API_KEY", "description": "API key.",
                                 "isRequired": true, "isSecret": true}
                            ]
                        }]
                    },
                    "_meta": {}
                }]
            }),
            "/v0/servers" => json!({"servers": []}),
            "/@acme/weather-mcp/2.0.1" => json!({"version": "2.0.1"}),
            _ => return (StatusCode::NOT_FOUND, axum::Json(json!({}))),
        };
        (StatusCode::OK, axum::Json(body))
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    PackageSources::all_at(&format!("http://{addr}"))
}

/// Mirrors src/main.rs: the by-name routes are deploy routes.
async fn build_app(catalog: &str) -> Router {
    // Installs start a readiness probe; keep it off the developer's Docker.
    unsafe { std::env::set_var("DOCKER_HOST", "tcp://127.0.0.1:9") };
    let state = AppState::new(
        catalog,
        "/nonexistent/users.json",
        Arc::new(local_engine(JWT_SECRET)),
        None,
    );
    state.package_sources.set(mock_sources().await).unwrap();
    let deploy_routes = Router::new()
        .route("/by-name/preview", post(preview_by_name))
        .route("/by-name/install", post(install_by_name))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_deploy_access,
        ));
    Router::new()
        .nest("/admin", deploy_routes)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            unified_auth_middleware,
        ))
        .with_state(state)
}

fn post_json(path: &str, bearer: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(AUTHORIZATION, format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn json_body(res: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
}

// @lat: [[install-by-name#Tests#Install route with a mocked registry]]
#[tokio::test]
async fn previews_and_installs_a_registry_server_with_its_secret() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    let catalog = catalog.to_str().unwrap();
    let app = build_app(catalog).await;
    let admin = token("alice", &["admin"]);

    let res = app
        .clone()
        .oneshot(post_json(
            "/admin/by-name/preview",
            &admin,
            json!({"query": "io.github.acme/weather"}),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let preview = json_body(res).await;
    assert_eq!(preview["version"], "2.0.1");
    assert_eq!(preview["name"], "weather");
    assert_eq!(preview["pinned_query"], "io.github.acme/weather@2.0.0");
    assert_eq!(preview["secrets"]["WEATHER_API_KEY"]["required"], true);
    assert!(
        preview["manifest"]
            .as_str()
            .unwrap()
            .contains("npx --yes @acme/weather-mcp@2.0.1")
    );
    // Previewing installs nothing.
    assert!(!std::path::Path::new(catalog).exists());

    // The required secret must be given.
    let res = app
        .clone()
        .oneshot(post_json(
            "/admin/by-name/install",
            &admin,
            json!({"query": preview["pinned_query"]}),
        ))
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::BAD_REQUEST,
        "{:?}",
        json_body(res).await
    );

    let res = app
        .clone()
        .oneshot(post_json(
            "/admin/by-name/install",
            &admin,
            json!({
                "query": preview["pinned_query"],
                "secrets": {"WEATHER_API_KEY": "k-123"},
            }),
        ))
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::CREATED,
        "{:?}",
        json_body(res).await
    );
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(catalog).unwrap()).unwrap();
    let svc = &saved["services"]["weather"];
    assert_eq!(svc["container"]["image"], "supercorp/supergateway:latest");
    assert_eq!(
        svc["container"]["command"][1],
        "npx --yes @acme/weather-mcp@2.0.1"
    );
    assert_eq!(svc["source"]["kind"], "registry");
    assert_eq!(svc["source"]["id"], "io.github.acme/weather");
    assert_eq!(svc["source"]["version"], "2.0.1");
    assert_eq!(svc["deployed_by"], "alice");
    assert_eq!(svc["interface"]["path"], "/mcp");

    // Unknown names are a 404; bad names a 400.
    let res = app
        .clone()
        .oneshot(post_json(
            "/admin/by-name/preview",
            &admin,
            json!({"query": "io.github.acme/nothing"}),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let res = app
        .clone()
        .oneshot(post_json(
            "/admin/by-name/preview",
            &admin,
            json!({"query": "npm:x;rm -rf /"}),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

// @lat: [[install-by-name#Tests#Who may install]]
#[tokio::test]
async fn deployers_install_but_not_over_others_and_viewers_cannot() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    let catalog = catalog.to_str().unwrap();
    let app = build_app(catalog).await;
    let body = |name: &str| {
        json!({
            "query": "io.github.acme/weather",
            "name": name,
            "secrets": {"WEATHER_API_KEY": "k"},
            "replace": true,
        })
    };

    let viewer = token("vera", &["viewer"]);
    let res = app
        .clone()
        .oneshot(post_json("/admin/by-name/preview", &viewer, body("w")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    let admin = token("alice", &["admin"]);
    let res = app
        .clone()
        .oneshot(post_json("/admin/by-name/install", &admin, body("alices")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);

    let deployer = token("dan", &["deployer"]);
    let res = app
        .clone()
        .oneshot(post_json("/admin/by-name/install", &deployer, body("dans")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    // A deployer may not replace an app someone else deployed.
    let res = app
        .clone()
        .oneshot(post_json(
            "/admin/by-name/install",
            &deployer,
            body("alices"),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}
