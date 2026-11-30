//! End-to-end tests for Amoeba's OAuth authorization server: discovery,
//! sign-in and consent, the code and refresh grants, per-service audience,
//! and revocation.

use amoeba::apps::state::AppLifecycleState;
use amoeba::auth::jwt::local_engine_with_revocation;
use amoeba::auth::middleware::{require_admin_role, unified_auth_middleware};
use amoeba::auth::revocation::RevocationStore;
use amoeba::auth::users::UserStore;
use amoeba::config::settings::OAuthSettings;
use amoeba::oauth::OAuthServer;
use amoeba::oauth::clients::Client;
use amoeba::oauth::pkce;
use amoeba::routing::admin::delete_user;
use amoeba::routing::oauth;
use amoeba::routing::proxy::proxy_handler;
use amoeba::routing::resource_metadata;
use amoeba::state::AppState;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
    middleware,
    routing::{any, get, post},
};
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;

const SECRET: &str = "test-oauth-secret";
const ORIGIN: &str = "https://gw.example.com";
const CLIENT_ID: &str = "https://claude.ai/oauth/mcp-client.json";
const REDIRECT: &str = "https://claude.ai/api/mcp/auth_callback";
const VERIFIER: &str = "dBjftJeZ4CVP-mJ92K1z9RGeEuR_kZtYbRSkDgdWgJE";

struct Gateway {
    app: Router,
    state: Arc<AppState>,
    _dir: tempfile::TempDir,
}

fn service(roles: &[&str]) -> Value {
    json!({
        "placement": { "type": "vm", "ip": "127.0.0.1", "port": 1, "cooldown_seconds": 120 },
        "container": { "image": "does-not-exist-in-this-test" },
        "permissions": { "read": roles, "add": roles },
        "tools": { "approved": { "search_invoices": "x", "delete_invoice": "y" } }
    })
}

fn gateway(registration: bool) -> Gateway {
    unsafe { std::env::set_var("AMOEBA_READINESS_TIMEOUT_MS", "200") };
    let dir = tempfile::tempdir().unwrap();
    let services = dir.path().join("services.json");
    std::fs::write(
        &services,
        json!({
            "version": 1,
            "machines": { "local": { "type": "vm", "drivers": ["docker"], "resources": {} } },
            "services": {
                "finance-db": service(&["analyst"]),
                "lightpanda": service(&["analyst"]),
            }
        })
        .to_string(),
    )
    .unwrap();
    let users = dir.path().join("users.json");
    let mut store = UserStore::default();
    store
        .add_user("dicky", "hunter2", vec!["analyst".into()], "org_hq".into())
        .unwrap();
    store
        .add_user("admin", "admin-pw", vec!["admin".into()], "org_hq".into())
        .unwrap();
    store.save(users.to_str().unwrap()).unwrap();

    let revocation = RevocationStore::new();
    let engine = Arc::new(local_engine_with_revocation(SECRET, revocation.clone()));
    let state = AppState::new(
        services.to_str().unwrap(),
        users.to_str().unwrap(),
        engine,
        Some(revocation),
    );
    for name in ["finance-db", "lightpanda"] {
        state.set_app_state(name, Arc::new(AppLifecycleState::ready()));
    }
    let server = OAuthServer::new(
        &OAuthSettings {
            enabled: true,
            public_url: Some(ORIGIN.into()),
            dynamic_client_registration: registration,
            ..Default::default()
        },
        SECRET.as_bytes(),
        Some(dir.path()),
    )
    .unwrap();
    server.clients.preload(Client {
        client_id: CLIENT_ID.into(),
        client_name: Some("Claude".into()),
        redirect_uris: vec![REDIRECT.into()],
        client_uri: None,
    });
    let _ = state.oauth.set(Arc::new(server));
    let _ = state.authorization_servers.set(vec![ORIGIN.into()]);

    let admin = Router::new()
        .route(
            "/users/:username",
            axum::routing::delete(delete_user).patch(amoeba::routing::admin::update_user),
        )
        .route("/oauth/connections", get(oauth::list_connections))
        .route(
            "/oauth/connections/:id",
            axum::routing::delete(oauth::revoke_connection),
        )
        .route_layer(middleware::from_fn(require_admin_role))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            unified_auth_middleware,
        ));
    let app = Router::new()
        .route(oauth::METADATA_PATH, get(oauth::metadata))
        .route(
            "/.well-known/oauth-protected-resource/v1/:service_name",
            get(resource_metadata::metadata_root),
        )
        .route(
            "/oauth/authorize",
            get(oauth::authorize).post(oauth::authorize_submit),
        )
        .route("/oauth/token", post(oauth::token))
        .route("/oauth/register", post(oauth::register))
        .route(
            amoeba::routing::hub::HUB_PATH,
            post(amoeba::routing::hub::handle),
        )
        .route("/v1/:service_name/*subpath", any(proxy_handler))
        .nest("/admin", admin)
        .with_state(state.clone());
    Gateway {
        app,
        state,
        _dir: dir,
    }
}

async fn send(app: &Router, req: Request<Body>) -> axum::response::Response {
    app.clone().oneshot(req).await.unwrap()
}

async fn body_json(res: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

async fn body_text(res: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn form(pairs: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

fn post_form(uri: &str, pairs: &[(&str, &str)]) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form(pairs)))
        .unwrap()
}

fn authorize_pairs<'a>(resource: &'a str, challenge: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("response_type", "code"),
        ("client_id", CLIENT_ID),
        ("redirect_uri", REDIRECT),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("state", "xyz"),
        ("resource", resource),
        ("scope", "mcp"),
    ]
}

fn query_of(location: &str) -> std::collections::HashMap<String, String> {
    url::Url::parse(location)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

/// Signs in on the consent page and returns the code from the redirect.
async fn get_code(gw: &Gateway, service: &str) -> String {
    get_code_for(gw, &format!("{ORIGIN}/v1/{service}/")).await
}

async fn get_code_for(gw: &Gateway, resource: &str) -> String {
    let resource = resource.to_string();
    let challenge = pkce::s256(VERIFIER);
    let mut pairs = authorize_pairs(&resource, &challenge);
    pairs.extend([
        ("username", "dicky"),
        ("password", "hunter2"),
        ("decision", "approve"),
    ]);
    let res = send(&gw.app, post_form("/oauth/authorize", &pairs)).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let location = res.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_string();
    assert!(location.starts_with(REDIRECT), "{location}");
    let q = query_of(&location);
    assert_eq!(q["state"], "xyz");
    assert_eq!(q["iss"], ORIGIN);
    q["code"].clone()
}

async fn exchange(gw: &Gateway, code: &str, verifier: &str) -> axum::response::Response {
    send(
        &gw.app,
        post_form(
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", REDIRECT),
                ("client_id", CLIENT_ID),
                ("code_verifier", verifier),
            ],
        ),
    )
    .await
}

async fn refresh(gw: &Gateway, token: &str) -> axum::response::Response {
    send(
        &gw.app,
        post_form(
            "/oauth/token",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", token),
                ("client_id", CLIENT_ID),
            ],
        ),
    )
    .await
}

fn call(uri: &str, token: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

// @lat: [[oauth#Discovery]]
#[tokio::test]
async fn discovery_points_clients_at_amoeba() {
    let gw = gateway(false);
    let meta = body_json(
        send(
            &gw.app,
            Request::get(oauth::METADATA_PATH)
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(meta["issuer"], ORIGIN);
    assert_eq!(
        meta["authorization_endpoint"],
        format!("{ORIGIN}/oauth/authorize")
    );
    assert_eq!(meta["code_challenge_methods_supported"], json!(["S256"]));
    assert_eq!(meta["client_id_metadata_document_supported"], json!(true));
    assert_eq!(
        meta["authorization_response_iss_parameter_supported"],
        json!(true)
    );
    assert!(meta.get("registration_endpoint").is_none());

    // The protected resource names Amoeba itself, at the fixed public URL
    // whatever X-Forwarded-Host says.
    let res = send(
        &gw.app,
        Request::get("/.well-known/oauth-protected-resource/v1/finance-db")
            .header("x-forwarded-host", "evil.example")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let prm = body_json(res).await;
    assert_eq!(prm["resource"], format!("{ORIGIN}/v1/finance-db/"));
    assert_eq!(prm["authorization_servers"], json!([ORIGIN]));
}

// @lat: [[oauth#Sign-in and consent]]
#[tokio::test]
async fn consent_page_names_the_app_and_service() {
    let gw = gateway(false);
    let resource = format!("{ORIGIN}/v1/finance-db/");
    let challenge = pkce::s256(VERIFIER);
    let uri = format!(
        "/oauth/authorize?{}",
        form(&authorize_pairs(&resource, &challenge))
    );
    let res = send(&gw.app, Request::get(uri).body(Body::empty()).unwrap()).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::X_FRAME_OPTIONS], "DENY");
    let html = body_text(res).await;
    assert!(html.contains("Connect Claude to finance-db"));
    assert!(html.contains("search_invoices"));

    // A wrong password re-shows the page; no code.
    let mut pairs = authorize_pairs(&resource, &challenge);
    pairs.extend([
        ("username", "dicky"),
        ("password", "nope"),
        ("decision", "approve"),
    ]);
    let res = send(&gw.app, post_form("/oauth/authorize", &pairs)).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // Deny goes back with access_denied.
    let mut pairs = authorize_pairs(&resource, &challenge);
    pairs.push(("decision", "deny"));
    let res = send(&gw.app, post_form("/oauth/authorize", &pairs)).await;
    let q = query_of(res.headers()[header::LOCATION].to_str().unwrap());
    assert_eq!(q["error"], "access_denied");
}

// @lat: [[oauth#Sign-in and consent#Unregistered redirects are refused]]
#[tokio::test]
async fn unregistered_redirect_uri_is_refused_without_redirecting() {
    let gw = gateway(false);
    let resource = format!("{ORIGIN}/v1/finance-db/");
    let challenge = pkce::s256(VERIFIER);
    let mut pairs = authorize_pairs(&resource, &challenge);
    pairs[2] = ("redirect_uri", "https://evil.example/steal");
    let uri = format!("/oauth/authorize?{}", form(&pairs));
    let res = send(&gw.app, Request::get(uri).body(Body::empty()).unwrap()).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert!(res.headers().get(header::LOCATION).is_none());

    // Without PKCE the error goes back to the (registered) client.
    let mut pairs = authorize_pairs(&resource, &challenge);
    pairs[4] = ("code_challenge_method", "plain");
    let uri = format!("/oauth/authorize?{}", form(&pairs));
    let res = send(&gw.app, Request::get(uri).body(Body::empty()).unwrap()).await;
    let q = query_of(res.headers()[header::LOCATION].to_str().unwrap());
    assert_eq!(q["error"], "invalid_request");
}

// @lat: [[oauth#Tokens#Codes are single use and need PKCE]]
#[tokio::test]
async fn a_code_works_once_and_only_with_the_right_verifier() {
    let gw = gateway(false);
    let code = get_code(&gw, "finance-db").await;
    let wrong = "x".repeat(43);
    assert_eq!(
        exchange(&gw, &code, &wrong).await.status(),
        StatusCode::BAD_REQUEST
    );
    // The failed attempt burned the code.
    assert_eq!(
        exchange(&gw, &code, VERIFIER).await.status(),
        StatusCode::BAD_REQUEST
    );

    let code = get_code(&gw, "finance-db").await;
    let res = exchange(&gw, &code, VERIFIER).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
    let tokens = body_json(res).await;
    assert_eq!(tokens["token_type"], "Bearer");
    assert_eq!(tokens["scope"], "mcp");
    assert!(tokens["refresh_token"].is_string());
    let again = exchange(&gw, &code, VERIFIER).await;
    assert_eq!(body_json(again).await["error"], "invalid_grant");
}

// @lat: [[oauth#Tokens#One service per token]]
#[tokio::test]
async fn a_token_works_only_on_its_own_service() {
    let gw = gateway(false);
    let code = get_code(&gw, "finance-db").await;
    let tokens = body_json(exchange(&gw, &code, VERIFIER).await).await;
    let access = tokens["access_token"].as_str().unwrap();

    // Past auth and the role check; the test image then fails to boot (503).
    let res = send(&gw.app, call("/v1/finance-db/mcp", access)).await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);

    let res = send(&gw.app, call("/v1/lightpanda/mcp", access)).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let challenge = res.headers()[header::WWW_AUTHENTICATE].to_str().unwrap();
    assert!(challenge.contains("error=\"invalid_token\""), "{challenge}");

    // Nor does it open the admin API.
    let res = send(&gw.app, call("/admin/oauth/connections", access)).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

// @lat: [[oauth#Refresh tokens]]
#[tokio::test]
async fn refresh_tokens_rotate_and_reuse_revokes_everything() {
    let gw = gateway(false);
    let code = get_code(&gw, "finance-db").await;
    let first = body_json(exchange(&gw, &code, VERIFIER).await).await;
    let r1 = first["refresh_token"].as_str().unwrap().to_string();

    let second = body_json(refresh(&gw, &r1).await).await;
    let access2 = second["access_token"].as_str().unwrap().to_string();
    let r2 = second["refresh_token"].as_str().unwrap().to_string();
    assert_ne!(r1, r2);
    assert_eq!(
        send(&gw.app, call("/v1/finance-db/mcp", &access2))
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );

    // The old refresh token again: the connection and its tokens end.
    assert_eq!(refresh(&gw, &r1).await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(refresh(&gw, &r2).await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        send(&gw.app, call("/v1/finance-db/mcp", &access2))
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

// @lat: [[oauth#Connected apps]]
#[tokio::test]
async fn admins_see_and_revoke_connections_and_deleting_a_user_ends_them() {
    let gw = gateway(false);
    let admin = gw
        .state
        .jwt_engine
        .issue_token(
            "admin",
            Some("org_hq"),
            &["admin".into()],
            std::time::Duration::from_secs(600),
        )
        .unwrap();

    let code = get_code(&gw, "finance-db").await;
    let tokens = body_json(exchange(&gw, &code, VERIFIER).await).await;
    let access = tokens["access_token"].as_str().unwrap().to_string();
    let listed =
        body_json(send(&gw.app, call("/admin/oauth/connections?user=dicky", &admin)).await).await;
    let connections = listed["connections"].as_array().unwrap();
    assert_eq!(connections.len(), 1);
    assert_eq!(connections[0]["client_name"], "Claude");
    assert_eq!(
        connections[0]["resource"],
        format!("{ORIGIN}/v1/finance-db/")
    );
    let id = connections[0]["id"].as_str().unwrap();

    let res = send(
        &gw.app,
        Request::delete(format!("/admin/oauth/connections/{id}"))
            .header(header::AUTHORIZATION, format!("Bearer {admin}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        send(&gw.app, call("/v1/finance-db/mcp", &access))
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // A second connection, then the user is removed.
    let code = get_code(&gw, "finance-db").await;
    let tokens = body_json(exchange(&gw, &code, VERIFIER).await).await;
    let refresh_token = tokens["refresh_token"].as_str().unwrap().to_string();
    let access = tokens["access_token"].as_str().unwrap().to_string();
    let res = send(
        &gw.app,
        Request::delete("/admin/users/dicky")
            .header(header::AUTHORIZATION, format!("Bearer {admin}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        refresh(&gw, &refresh_token).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send(&gw.app, call("/v1/finance-db/mcp", &access))
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

// @lat: [[oauth#Clients#Dynamic registration is opt-in]]
#[tokio::test]
async fn dynamic_registration_is_off_by_default() {
    let req = || {
        Request::post("/oauth/register")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "client_name": "Old client", "redirect_uris": ["http://localhost:5555/cb"] }).to_string(),
            ))
            .unwrap()
    };
    assert_eq!(
        send(&gateway(false).app, req()).await.status(),
        StatusCode::NOT_FOUND
    );

    let gw = gateway(true);
    let res = send(&gw.app, req()).await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let client = body_json(res).await;
    assert!(client["client_id"].as_str().unwrap().starts_with("dcr_"));
    let meta = body_json(
        send(
            &gw.app,
            Request::get(oauth::METADATA_PATH)
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(
        meta["registration_endpoint"],
        format!("{ORIGIN}/oauth/register")
    );
}

// @lat: [[gateway#Zero-idle tool hub#One sign-in for every app]]
#[tokio::test]
async fn one_oauth_sign_in_covers_the_hub_but_not_the_apps_directly() {
    let gw = gateway(false);
    let code = get_code_for(&gw, &format!("{ORIGIN}/mcp/hub")).await;
    let tokens = body_json(exchange(&gw, &code, VERIFIER).await).await;
    let access = tokens["access_token"].as_str().unwrap();

    let res = send(
        &gw.app,
        Request::post("/mcp/hub")
            .header(header::AUTHORIZATION, format!("Bearer {access}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        body_json(res).await["result"]["tools"][0]["name"],
        "search_tools"
    );

    // A hub token is not a token for an app.
    let res = send(&gw.app, call("/v1/finance-db/mcp", access)).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

// @lat: [[users#Safety rules#Changes reach connected apps]]
#[tokio::test]
async fn a_password_change_ends_connections_and_a_role_change_ends_tokens() {
    let gw = gateway(false);
    let admin = gw
        .state
        .jwt_engine
        .issue_token(
            "admin",
            Some("org_hq"),
            &["admin".into()],
            std::time::Duration::from_secs(600),
        )
        .unwrap();
    let patch = |body: Value| {
        Request::patch("/admin/users/dicky")
            .header(header::AUTHORIZATION, format!("Bearer {admin}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };

    // New roles: the current access token stops, the connection stays and a
    // refresh carries the new roles.
    let code = get_code(&gw, "finance-db").await;
    let tokens = body_json(exchange(&gw, &code, VERIFIER).await).await;
    let access = tokens["access_token"].as_str().unwrap().to_string();
    let refresh_token = tokens["refresh_token"].as_str().unwrap().to_string();
    assert_eq!(
        send(&gw.app, patch(json!({"roles": ["analyst", "viewer"]})))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        send(&gw.app, call("/v1/finance-db/mcp", &access))
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let renewed = refresh(&gw, &refresh_token).await;
    assert_eq!(renewed.status(), StatusCode::OK);
    let renewed = body_json(renewed).await;

    // New password: the connection ends.
    assert_eq!(
        send(&gw.app, patch(json!({"password": "a-new-long-password"})))
            .await
            .status(),
        StatusCode::OK
    );
    let r2 = renewed["refresh_token"].as_str().unwrap();
    assert_eq!(refresh(&gw, r2).await.status(), StatusCode::BAD_REQUEST);
}
