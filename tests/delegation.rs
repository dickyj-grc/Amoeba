//! Calls on behalf of the caller, end to end: a real gateway in front of a
//! "scraper" app that calls other services through the gateway with the token
//! it was given, as a Playwright or Stagehand app calls a hosted browser.
//!
//! Services have no idle stop, so no container driver is involved.

use amoeba::apps::state::AppLifecycleState;
use amoeba::auth::jwt::local_engine_with_revocation;
use amoeba::auth::middleware::{
    require_admin_role, require_deploy_access, unified_auth_middleware,
};
use amoeba::auth::revocation::RevocationStore;
use amoeba::auth::users::UserStore;
use amoeba::config::settings::OAuthSettings;
use amoeba::oauth::{OAuthServer, clients::Client, pkce};
use amoeba::routing::admin::{create_user, list_users};
use amoeba::routing::apps_admin::{issue_service_token, list_apps};
use amoeba::routing::auth::{issue_mcp_token, login};
use amoeba::routing::proxy::{proxy_handler, proxy_handler_root};
use amoeba::routing::{oauth, sign_in};
use amoeba::state::AppState;
use axum::{
    Router,
    extract::Query,
    http::HeaderMap,
    middleware,
    routing::{any, get as get_route, post},
};
use jsonwebtoken::{EncodingKey, Header, encode};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::net::TcpListener;

const JWT_SECRET: &str = "test-delegation-secret";
const CALLER_TOKEN: &str = "x-amoeba-caller-token";
const ORIGIN: &str = "https://gw.example.com";
const CLIENT_ID: &str = "https://claude.ai/oauth/mcp-client.json";
const REDIRECT: &str = "https://claude.ai/api/mcp/auth_callback";
const PASSWORD: &str = "a long password";

#[derive(Serialize)]
struct TestClaims {
    sub: String,
    org_id: Option<String>,
    roles: Vec<String>,
    exp: usize,
    jti: String,
}

fn token(roles: &[&str], jti: &str) -> String {
    let claims = TestClaims {
        sub: "alice".into(),
        org_id: Some("acme".into()),
        roles: roles.iter().map(|r| r.to_string()).collect(),
        exp: 9_999_999_999,
        jti: jti.into(),
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(JWT_SECRET.as_bytes()).unwrap(),
    )
    .unwrap()
}

/// Serves `app` on a free local port.
async fn serve(app: Router) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

/// A service that reports who the gateway said is calling.
fn whoami_app() -> Router {
    Router::new().fallback(|headers: HeaderMap| async move {
        let get = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("-")
                .to_string()
        };
        format!(
            "user={} roles={} caller-token={}",
            get("x-amoeba-user"),
            get("x-amoeba-roles"),
            if headers.contains_key(CALLER_TOKEN) {
                "yes"
            } else {
                "no"
            }
        )
    })
}

/// The app acting for its caller: `GET /fetch?target=<service>` calls that
/// service through the gateway with the token it was given and reports the
/// answer; `GET /token` hands back the token itself.
fn scraper_app(gateway: u16) -> Router {
    Router::new()
        .route(
            "/token",
            any(|headers: HeaderMap| async move {
                headers
                    .get(CALLER_TOKEN)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string()
            }),
        )
        .route(
            "/fetch",
            any(
                move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| async move {
                    let Some(token) = headers.get(CALLER_TOKEN).and_then(|v| v.to_str().ok())
                    else {
                        return "no caller token".to_string();
                    };
                    let res = reqwest::Client::new()
                        .get(format!("http://127.0.0.1:{gateway}/v1/{}/", q["target"]))
                        .bearer_auth(token)
                        .send()
                        .await
                        .unwrap();
                    format!("{} {}", res.status().as_u16(), res.text().await.unwrap())
                },
            ),
        )
}

struct Gateway {
    port: u16,
    revocations: RevocationStore,
    users_file: String,
}

/// A gateway with `scraper` (calls `browser` and `admin-browser`), `browser`
/// (analysts may use it), `admin-browser` (admins only) and `other` (analysts
/// may use it, but the scraper did not declare it). `bob` deployed `browser`.
/// The admin, sign-in and OAuth routes have the same gates as in `main.rs`.
async fn spawn_gateway() -> Gateway {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = listener.local_addr().unwrap().port();
    let scraper = serve(scraper_app(gateway)).await;
    let whoami = serve(whoami_app()).await;

    let service = |port: u16, roles: &[&str]| {
        json!({
            "placement": { "type": "vm", "ip": "127.0.0.1", "port": port, "cooldown_seconds": null },
            "container": { "image": "not-started-in-this-test" },
            "permissions": { "read": roles }
        })
    };
    let mut scraper_service = service(scraper, &["analyst", "deployer", "admin"]);
    scraper_service["calls"] = json!(["browser", "admin-browser"]);
    let mut browser_service = service(whoami, &["analyst", "deployer"]);
    browser_service["deployed_by"] = json!("bob");
    let dir = tempfile::tempdir().unwrap().keep();
    let users_file = dir.join("users.json").to_str().unwrap().to_string();
    let catalog = dir.join("services.json");
    std::fs::write(
        &catalog,
        json!({
            "version": 1,
            "machines": { "local": { "type": "vm", "drivers": ["docker"], "resources": {} } },
            "services": {
                "scraper": scraper_service,
                "browser": browser_service,
                "admin-browser": service(whoami, &["admin"]),
                "other": service(whoami, &["analyst"]),
            }
        })
        .to_string(),
    )
    .unwrap();

    let revocations = RevocationStore::new();
    let state = AppState::new(
        catalog.to_str().unwrap(),
        &users_file,
        Arc::new(local_engine_with_revocation(
            JWT_SECRET,
            revocations.clone(),
        )),
        Some(revocations.clone()),
    );
    for name in ["scraper", "browser", "admin-browser", "other"] {
        state.set_app_state(name, Arc::new(AppLifecycleState::ready()));
    }
    let oauth_server = OAuthServer::new(
        &OAuthSettings {
            enabled: true,
            public_url: Some(ORIGIN.into()),
            ..Default::default()
        },
        JWT_SECRET.as_bytes(),
        Some(&dir),
    )
    .unwrap();
    oauth_server.clients.preload(Client {
        client_id: CLIENT_ID.into(),
        client_name: Some("Claude".into()),
        redirect_uris: vec![REDIRECT.into()],
        client_uri: None,
    });
    let _ = state.oauth.set(Arc::new(oauth_server));

    let signed_in = || middleware::from_fn_with_state(state.clone(), unified_auth_middleware);
    let deploy_routes = Router::new()
        .route("/apps", get_route(list_apps))
        .route("/apps/:name/token", post(issue_service_token))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_deploy_access,
        ))
        .route_layer(signed_in());
    let admin_routes = Router::new()
        .route("/users", post(create_user).get(list_users))
        .route_layer(middleware::from_fn(require_admin_role))
        .route_layer(signed_in())
        .merge(deploy_routes);
    let auth_routes = Router::new()
        .route("/mcp-token", post(issue_mcp_token))
        .route("/me", get_route(sign_in::me))
        .route_layer(signed_in())
        .route("/login", post(login));
    let router = Router::new()
        .route("/v1/:service_name/", any(proxy_handler_root))
        .route("/v1/:service_name/*subpath", any(proxy_handler))
        .route("/oauth/authorize", post(oauth::authorize_submit))
        .route("/oauth/token", post(oauth::token))
        .nest("/admin", admin_routes)
        .nest("/auth", auth_routes)
        .with_state(state);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Gateway {
        port: gateway,
        revocations,
        users_file,
    }
}

async fn get(gateway: u16, path: &str, token: &str, extra: Option<(&str, &str)>) -> (u16, String) {
    let mut req = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{gateway}{path}"))
        .bearer_auth(token);
    if let Some((name, value)) = extra {
        req = req.header(name, value);
    }
    let res = req.send().await.unwrap();
    (res.status().as_u16(), res.text().await.unwrap())
}

// @lat: [[gateway#Calls for the caller#Downstream checks the caller]]
#[tokio::test]
async fn the_app_calls_other_services_as_its_caller() {
    let gw = spawn_gateway().await;
    let analyst = token(&["analyst"], "alice-1");

    // The browser sees alice and her roles, not the scraper.
    let (status, body) = get(gw.port, "/v1/scraper/fetch?target=browser", &analyst, None).await;
    assert_eq!(status, 200);
    assert_eq!(body, "200 user=alice roles=analyst caller-token=no");

    // A service that does not grant alice's role refuses her, through the
    // scraper as directly.
    let (_, body) = get(
        gw.port,
        "/v1/scraper/fetch?target=admin-browser",
        &analyst,
        None,
    )
    .await;
    assert!(body.starts_with("403"), "{body}");
}

// @lat: [[gateway#Calls for the caller#Only the declared services]]
#[tokio::test]
async fn the_token_works_only_on_the_declared_services() {
    let gw = spawn_gateway().await;
    let analyst = token(&["analyst"], "alice-2");

    // alice may use `other`, but the scraper did not declare it.
    let (status, _) = get(gw.port, "/v1/other/", &analyst, None).await;
    assert_eq!(status, 200);
    let (_, body) = get(gw.port, "/v1/scraper/fetch?target=other", &analyst, None).await;
    assert!(body.starts_with("403"), "{body}");
}

// @lat: [[gateway#Calls for the caller#Only for apps that declare calls]]
#[tokio::test]
async fn only_declaring_apps_get_a_token_and_callers_cannot_forge_one() {
    let gw = spawn_gateway().await;
    let analyst = token(&["analyst"], "alice-3");

    // `browser` declares no calls, and a token the caller sends is dropped.
    let (_, body) = get(
        gw.port,
        "/v1/browser/",
        &analyst,
        Some((CALLER_TOKEN, "forged")),
    )
    .await;
    assert!(body.ends_with("caller-token=no"), "{body}");

    // The scraper gets the gateway's token, not the caller's copy.
    let (_, issued) = get(
        gw.port,
        "/v1/scraper/token",
        &analyst,
        Some((CALLER_TOKEN, "forged")),
    )
    .await;
    assert_ne!(issued, "forged");
    assert!(!issued.is_empty());
}

// @lat: [[gateway#Calls for the caller#Revoked with the caller]]
#[tokio::test]
async fn revoking_the_callers_token_revokes_the_apps() {
    let gw = spawn_gateway().await;
    let analyst = token(&["analyst"], "alice-4");
    let (_, delegated) = get(gw.port, "/v1/scraper/token", &analyst, None).await;
    assert_eq!(get(gw.port, "/v1/browser/", &delegated, None).await.0, 200);

    gw.revocations.revoke("alice-4".into()).await;
    assert_eq!(get(gw.port, "/v1/browser/", &delegated, None).await.0, 401);
}

/// `POST`s JSON; the status and the answer, `Null` when it is not JSON.
async fn post_json(gateway: u16, path: &str, token: &str, body: Value) -> (u16, Value) {
    let res = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{gateway}{path}"))
        .bearer_auth(token)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    let answer = serde_json::from_str(&res.text().await.unwrap()).unwrap_or(Value::Null);
    (status, answer)
}

async fn sign_in_as(gw: &Gateway, user: &str) -> (u16, Value) {
    let body = json!({ "username": user, "password": PASSWORD });
    post_json(gw.port, "/auth/login", "", body).await
}

/// Adds `user` and signs them in with their password.
async fn new_sign_in(gw: &Gateway, user: &str, roles: &[&str]) -> String {
    let roles = roles.iter().map(|r| r.to_string()).collect();
    let mut store = UserStore::default();
    store
        .add_user(user, PASSWORD, roles, "acme".into())
        .unwrap();
    store.save(&gw.users_file).unwrap();
    let (status, answer) = sign_in_as(gw, user).await;
    assert_eq!(status, 200);
    answer["token"].as_str().unwrap().to_string()
}

/// What the scraper is handed when `token`'s owner calls it.
async fn handed_to_the_scraper(gw: &Gateway, token: &str) -> String {
    let (status, delegated) = get(gw.port, "/v1/scraper/token", token, None).await;
    assert_eq!(status, 200);
    assert!(!delegated.is_empty() && delegated != token);
    delegated
}

/// An access token for the scraper, as Claude gets it: `user` signs in on
/// the consent page and the code is exchanged.
async fn oauth_token(gw: &Gateway, user: &str) -> String {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let send = |path: &str, pairs: &[(&str, &str)]| {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(pairs)
            .finish();
        http.post(format!("http://127.0.0.1:{}{path}", gw.port))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
    };
    let verifier = "dBjftJeZ4CVP-mJ92K1z9RGeEuR_kZtYbRSkDgdWgJE";
    let res = send(
        "/oauth/authorize",
        &[
            ("response_type", "code"),
            ("client_id", CLIENT_ID),
            ("redirect_uri", REDIRECT),
            ("code_challenge", &pkce::s256(verifier)),
            ("code_challenge_method", "S256"),
            ("resource", &format!("{ORIGIN}/v1/scraper/")),
            ("username", user),
            ("password", PASSWORD),
            ("decision", "approve"),
        ],
    )
    .await
    .unwrap();
    assert_eq!(res.status().as_u16(), 303);
    let back = url::Url::parse(res.headers()["location"].to_str().unwrap()).unwrap();
    let code = back.query_pairs().find(|(k, _)| k == "code").unwrap().1;
    let res = send(
        "/oauth/token",
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", REDIRECT),
            ("client_id", CLIENT_ID),
            ("code_verifier", verifier),
        ],
    )
    .await
    .unwrap();
    let answer: Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
    answer["access_token"].as_str().unwrap().to_string()
}

/// Uses `token` as an attacker would: reads the users, adds an admin of its
/// own, signs in as that admin, and mints a long-lived service token.
async fn take_over(gw: &Gateway, token: &str) -> Vec<(&'static str, u16)> {
    let mallory = json!({
        "username": "mallory", "password": PASSWORD, "roles": ["admin"], "org_id": "acme"
    });
    let year = json!({ "ttl_seconds": 366 * 24 * 60 * 60 });
    vec![
        (
            "GET users",
            get(gw.port, "/admin/users", token, None).await.0,
        ),
        (
            "POST users",
            post_json(gw.port, "/admin/users", token, mallory).await.0,
        ),
        ("new admin signs in", sign_in_as(gw, "mallory").await.0),
        (
            "POST service token",
            post_json(gw.port, "/admin/apps/browser/token", token, year)
                .await
                .0,
        ),
    ]
}

const TAKE_OVER_REFUSED: [(&str, u16); 4] = [
    ("GET users", 403),
    ("POST users", 403),
    ("new admin signs in", 401),
    ("POST service token", 403),
];

// @lat: [[gateway#Calls for the caller#The admin API refuses it]]
#[tokio::test]
async fn an_admins_delegated_token_does_not_open_the_admin_api() {
    let gw = spawn_gateway().await;
    let admin = new_sign_in(&gw, "root", &["admin"]).await;
    assert_eq!(get(gw.port, "/admin/users", &admin, None).await.0, 200);

    let delegated = handed_to_the_scraper(&gw, &admin).await;
    assert_eq!(take_over(&gw, &delegated).await, TAKE_OVER_REFUSED);

    // It still does what it is for.
    let on = async |service: &str| {
        get(gw.port, &format!("/v1/{service}/"), &delegated, None)
            .await
            .0
    };
    assert_eq!(on("admin-browser").await, 200);
    assert_eq!(on("other").await, 403);
    let (status, me) = get(gw.port, "/auth/me", &delegated, None).await;
    assert_eq!(status, 200);
    let me: Value = serde_json::from_str(&me).unwrap();
    assert_eq!(me["token"], "delegated");
    assert_eq!(me["services"], json!(["browser", "admin-browser"]));
    assert_eq!(me["admin_api"], false);
}

// @lat: [[gateway#Calls for the caller#The deploy routes refuse it]]
#[tokio::test]
async fn a_deployers_delegated_token_does_not_open_the_deploy_routes() {
    let gw = spawn_gateway().await;
    let bob = new_sign_in(&gw, "bob", &["deployer"]).await;
    let deploy = async |token: &str| {
        let hour = json!({ "ttl_seconds": 3600 });
        [
            get(gw.port, "/admin/apps", token, None).await.0,
            post_json(gw.port, "/admin/apps/browser/token", token, hour)
                .await
                .0,
        ]
    };
    assert_eq!(deploy(&bob).await, [200, 200]);

    let delegated = handed_to_the_scraper(&gw, &bob).await;
    assert_eq!(deploy(&delegated).await, [403, 403]);
    assert_eq!(get(gw.port, "/v1/browser/", &delegated, None).await.0, 200);
}

// @lat: [[gateway#Calls for the caller#Refused tokens stay refused]]
#[tokio::test]
async fn a_use_or_oauth_token_does_not_become_an_admin_token_through_an_app() {
    let gw = spawn_gateway().await;
    let admin = new_sign_in(&gw, "root", &["admin"]).await;
    let body = json!({ "ttl_seconds": 3600, "kind": "use" });
    let (status, issued) = post_json(gw.port, "/auth/mcp-token", &admin, body).await;
    assert_eq!(status, 200);
    let use_token = issued["token"].as_str().unwrap().to_string();
    let oauth = oauth_token(&gw, "root").await;

    // The admin API refuses both when they come directly...
    assert_eq!(get(gw.port, "/admin/users", &use_token, None).await.0, 403);
    assert_eq!(get(gw.port, "/admin/users", &oauth, None).await.0, 401);

    // ...and what an app gets for them.
    let mut answers = Vec::new();
    for token in [&use_token, &oauth] {
        let delegated = handed_to_the_scraper(&gw, token).await;
        answers.push(get(gw.port, "/admin/users", &delegated, None).await.0);
        assert_eq!(
            get(gw.port, "/v1/admin-browser/", &delegated, None).await.0,
            200
        );
    }
    assert_eq!(answers, [403, 403], "through a use token, an OAuth token");
}
