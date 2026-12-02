//! `POST /mcp` is the one MCP endpoint for installed services.

use amoeba::auth::jwt::local_engine;
use amoeba::routing::installed_mcp::{mcp_delete, mcp_get, mcp_handler};
use amoeba::state::AppState;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
    routing::post,
};
use jsonwebtoken::{EncodingKey, Header, encode};
use serde::Serialize;
use serde_json::json;
use tower::ServiceExt;

const JWT_SECRET: &str = "test-hub-mcp-secret";

#[derive(Serialize)]
struct TestClaims {
    sub: String,
    org_id: Option<String>,
    roles: Vec<String>,
    exp: usize,
    jti: String,
}

fn admin_token() -> String {
    let claims = TestClaims {
        sub: "tester".into(),
        org_id: None,
        roles: vec!["admin".into()],
        exp: 9_999_999_999,
        jti: "hub-test".into(),
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(JWT_SECRET.as_bytes()),
    )
    .unwrap()
}

fn app() -> Router {
    let jwt_engine = std::sync::Arc::new(local_engine(JWT_SECRET));
    let users = std::env::temp_dir().join(format!("amoeba-hub-mcp-{}.json", std::process::id()));
    let state = AppState::new(
        "/nonexistent/services.json",
        users.to_str().unwrap(),
        jwt_engine,
        None,
    );
    Router::new()
        .route("/mcp", post(mcp_handler).get(mcp_get).delete(mcp_delete))
        .with_state(state)
}

fn rpc(token: Option<&str>, body: serde_json::Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

// @lat: [[gateway#Installed-service MCP]]
#[tokio::test]
async fn lists_installed_services_for_a_valid_token() {
    let token = admin_token();
    let init = app()
        .oneshot(rpc(
            Some(&token),
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}),
        ))
        .await
        .unwrap();
    assert_eq!(init.status(), StatusCode::OK);
    let init_body = axum::body::to_bytes(init.into_body(), usize::MAX)
        .await
        .unwrap();
    let init_json: serde_json::Value = serde_json::from_slice(&init_body).unwrap();
    assert_eq!(init_json["result"]["serverInfo"]["name"], "amoeba");

    let listed = app()
        .oneshot(rpc(
            Some(&token),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        ))
        .await
        .unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    let body = axum::body::to_bytes(listed.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["result"]["tools"][0]["name"], "installed_services");
}

#[tokio::test]
async fn rejects_a_missing_token() {
    let res = app()
        .oneshot(rpc(
            None,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn get_does_not_open_a_server_stream() {
    let res = app()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/mcp")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
}
