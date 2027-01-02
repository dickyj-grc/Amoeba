//! Tokens of someone who was deleted, or whose password or roles changed, with
//! `amoeba-admin` or in the console: refused in the running gateway within
//! seconds, after a restart, and also once someone new has the same name.

use amoeba::apps::state::AppLifecycleState;
use amoeba::auth::delegation;
use amoeba::auth::issued::now_secs;
use amoeba::auth::jwt::local_engine_with_revocation;
use amoeba::auth::middleware::{require_admin_role, unified_auth_middleware};
use amoeba::auth::revocation::RevocationStore;
use amoeba::auth::users::UserStore;
use amoeba::config::settings::OAuthSettings;
use amoeba::oauth::OAuthServer;
use amoeba::oauth::clients::Client;
use amoeba::oauth::{codes::AuthCode, pkce};
use amoeba::routing::{admin, auth, oauth};
use amoeba::state::AppState;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
    middleware,
    routing::{get, patch, post},
};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower::ServiceExt;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const ORIGIN: &str = "https://gw.example.com";
const CLIENT_ID: &str = "https://claude.ai/oauth/mcp-client.json";
const REDIRECT: &str = "https://claude.ai/api/mcp/auth_callback";
const VERIFIER: &str = "dBjftJeZ4CVP-mJ92K1z9RGeEuR_kZtYbRSkDgdWgJE";
const PASSWORD: &str = "a-long-password";

struct Gateway {
    app: Router,
    state: Arc<AppState>,
}

fn path(dir: &Path, name: &str) -> String {
    dir.join(name).to_str().unwrap().to_string()
}

/// `ana` and `boss` are admins, `ben` an analyst.
fn home() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut store = UserStore::default();
    for (name, role) in [("ana", "admin"), ("boss", "admin"), ("ben", "analyst")] {
        store
            .add_user(name, PASSWORD, vec![role.into()], "org".into())
            .unwrap();
    }
    store.save(&path(dir.path(), "users.json")).unwrap();
    let services = json!({
        "version": 1,
        "machines": {},
        "services": { "finance-db": {
            "placement": { "type": "vm", "ip": "127.0.0.1", "port": 1, "cooldown_seconds": 120 },
            "container": { "image": "does-not-exist-in-this-test" },
            "permissions": { "read": ["analyst"] },
        }}
    });
    std::fs::write(dir.path().join("services.json"), services.to_string()).unwrap();
    dir
}

/// Starts a gateway on `dir`, as after a restart when one ran there before.
fn start(dir: &Path) -> Gateway {
    let revocation = RevocationStore::persistent(path(dir, "revoked_tokens.json"));
    let state = AppState::new(
        &path(dir, "services.json"),
        &path(dir, "users.json"),
        Arc::new(local_engine_with_revocation(SECRET, revocation.clone())),
        Some(revocation),
    );
    state.set_app_state("finance-db", Arc::new(AppLifecycleState::ready()));
    let settings = OAuthSettings {
        enabled: true,
        public_url: Some(ORIGIN.into()),
        ..Default::default()
    };
    let server = OAuthServer::new(&settings, SECRET.as_bytes(), Some(dir)).unwrap();
    server.clients.preload(Client {
        client_id: CLIENT_ID.into(),
        client_name: Some("Claude".into()),
        redirect_uris: vec![REDIRECT.into()],
        client_uri: None,
    });
    let _ = state.oauth.set(Arc::new(server));
    state.spawn_users_file_follower();
    let admin = Router::new()
        .route("/users", post(admin::create_user).get(admin::list_users))
        .route(
            "/users/:username",
            patch(admin::update_user).delete(admin::delete_user),
        )
        .route_layer(middleware::from_fn(require_admin_role));
    let app = Router::new()
        .nest("/admin", admin)
        .route("/auth/mcp-token", post(auth::issue_mcp_token))
        .route("/auth/mcp-tokens", get(auth::list_mcp_tokens))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            unified_auth_middleware,
        ))
        .route("/auth/login", post(auth::login))
        .route("/oauth/token", post(oauth::token))
        .with_state(state.clone());
    Gateway { app, state }
}

impl Gateway {
    async fn call(&self, method: &str, uri: &str, token: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        self.send(req).await
    }

    async fn send(&self, req: Request<Body>) -> (StatusCode, Value) {
        let res = self.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    async fn sign_in(&self, user: &str, password: &str) -> String {
        let body = json!({ "username": user, "password": password });
        let (status, body) = self.call("POST", "/auth/login", "", body).await;
        assert_eq!(status, StatusCode::OK, "{user} signs in");
        body["token"].as_str().unwrap().to_string()
    }

    async fn personal(&self, session: &str, kind: &str) -> String {
        let body = json!({ "kind": kind, "label": "t", "ttl_seconds": 86_400 });
        let (status, body) = self.call("POST", "/auth/mcp-token", session, body).await;
        assert_eq!(status, StatusCode::OK, "{kind}: {body}");
        body["token"].as_str().unwrap().to_string()
    }

    async fn oauth_token(&self, form: &[(&str, &str)]) -> (StatusCode, Value) {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        let req = Request::builder()
            .method("POST")
            .uri("/oauth/token")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap();
        self.send(req).await
    }

    /// What an AI app gets after the user's consent, to redeem once.
    fn code(&self, user: &str) -> String {
        let codes = &self.state.oauth.get().unwrap().codes;
        codes
            .issue(AuthCode {
                user: user.into(),
                client_id: CLIENT_ID.into(),
                client_name: None,
                redirect_uri: REDIRECT.into(),
                code_challenge: pkce::s256(VERIFIER),
                resource: format!("{ORIGIN}/v1/finance-db/"),
                scope: "mcp".into(),
                issued_at: now_secs(),
            })
            .unwrap()
    }

    async fn redeem(&self, code: &str) -> (StatusCode, Value) {
        self.oauth_token(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("client_id", CLIENT_ID),
            ("redirect_uri", REDIRECT),
            ("code_verifier", VERIFIER),
        ])
        .await
    }

    /// A connected AI app: its access and refresh token.
    async fn connect(&self, user: &str) -> (String, String) {
        let (status, body) = self.redeem(&self.code(user)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let get = |k: &str| body[k].as_str().unwrap().to_string();
        (get("access_token"), get("refresh_token"))
    }

    async fn accepts(&self, token: &str) -> bool {
        self.state.jwt_engine.verify_token(token).await.is_ok()
    }
}

/// Everything one person holds, by name.
struct Held {
    tokens: Vec<(&'static str, String)>,
    refresh: String,
}

impl Held {
    async fn by(gw: &Gateway, user: &str) -> Self {
        let session = gw.sign_in(user, PASSWORD).await;
        let (access, refresh) = gw.connect(user).await;
        let mut tokens = vec![("oauth", access)];
        for kind in ["use", "deploy", "admin"] {
            tokens.push((kind, gw.personal(&session, kind).await));
        }
        let claims = gw.state.jwt_engine.verify_token(&session).await.unwrap();
        let delegated = delegation::issue(&claims, "scraper", &["finance-db".into()]).unwrap();
        tokens.push(("delegated", delegated));
        tokens.push(("sign-in", session));
        Self { tokens, refresh }
    }

    /// What still works, waiting up to `patience` for all of it to end. The
    /// refresh token is tried last, once: trying uses it up.
    async fn left(&self, gw: &Gateway, patience: Duration) -> Vec<&'static str> {
        let deadline = Instant::now() + patience;
        let mut left = loop {
            let mut left = Vec::new();
            for (name, token) in &self.tokens {
                if gw.accepts(token).await {
                    left.push(*name);
                }
            }
            if left.is_empty() || Instant::now() >= deadline {
                break left;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let (status, _) = gw
            .oauth_token(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", &self.refresh),
                ("client_id", CLIENT_ID),
            ])
            .await;
        if status == StatusCode::OK {
            left.push("oauth refresh");
        }
        left
    }
}

fn on_the_server(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_amoeba-admin"))
        .args(args)
        .arg("--users-file")
        .arg(dir.join("users.json"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
}

/// Past the second of the last change: a token from that second is refused.
async fn next_second() {
    tokio::time::sleep(Duration::from_millis(1100)).await;
}

const SOON: Duration = Duration::from_secs(5);

/// The gateway locks `users.json` changes per process, and in use a process has one gateway. So
/// these tests take turns: a dozen gateways here would wait for each other, not for the file.
static ALONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Copy, Debug)]
enum Change {
    Server(&'static [&'static [&'static str]]),
    Console(&'static [&'static str]),
}

const ADD: &[&str] = &[
    "add-user", "ana", PASSWORD, "--roles", "analyst", "--org", "o",
];

impl Change {
    async fn make(self, gw: &Gateway, dir: &Path) {
        match self {
            Change::Server(commands) => commands.iter().for_each(|c| on_the_server(dir, c)),
            Change::Console(steps) => {
                let boss = gw.sign_in("boss", PASSWORD).await;
                for step in steps {
                    let (method, uri, body) = match *step {
                        "delete" => ("DELETE", "/admin/users/ana", json!({})),
                        "create" => (
                            "POST",
                            "/admin/users",
                            json!({ "username": "ana", "password": PASSWORD,
                                "roles": ["analyst"], "org_id": "o" }),
                        ),
                        "password" => (
                            "PATCH",
                            "/admin/users/ana",
                            json!({ "password": "another-password" }),
                        ),
                        "demote" => ("PATCH", "/admin/users/ana", json!({ "roles": ["analyst"] })),
                        other => panic!("{other}"),
                    };
                    let (status, body) = gw.call(method, uri, &boss, body).await;
                    assert!(status.is_success(), "{step}: {status} {body}");
                }
            }
        }
    }
}

/// Makes `change` twice, on gateways of their own: what `ana` held is tried on
/// the running one, and on one started after. Nobody else is touched.
async fn nothing_is_left_after(label: &str, change: Change) {
    only_left_after(label, change, &[]).await;
}

/// The same, for a change that lets `ana` keep `kept`.
async fn only_left_after(label: &str, change: Change, kept: &[&str]) {
    let mut failed = Vec::new();
    for restart in [false, true] {
        let dir = home();
        let mut gw = start(dir.path());
        let (ana, ben) = (
            Held::by(&gw, "ana").await,
            gw.sign_in("ben", PASSWORD).await,
        );
        let service = gw
            .state
            .jwt_engine
            .issue_service_token(
                "mcp:ana",
                Some("org"),
                &["mcp:ana".into()],
                SOON * 60,
                false,
            )
            .unwrap()
            .0;
        next_second().await;
        change.make(&gw, dir.path()).await;
        let mut patience = SOON;
        if restart {
            gw = start(dir.path());
            patience = Duration::ZERO;
        }
        // What should stay is tried once; waiting for it to end is pointless.
        let left = ana.left(&gw, patience).await;
        let when = if restart { "restarted" } else { "running" };
        println!("LEFT | {label} | {when} | {}", left.join(", "));
        if left != kept {
            failed.push(format!("{when}: {left:?}"));
        }
        assert!(gw.accepts(&ben).await, "{label}: someone else's session");
        assert!(gw.accepts(&service).await, "{label}: a service token");
    }
    assert!(failed.is_empty(), "{label}: {failed:?}");
}

// @lat: [[users#Deleting a user#Deleted on the server]]
#[tokio::test]
async fn deleted_on_the_server_nothing_is_left() {
    let _alone = ALONE.lock().await;
    nothing_is_left_after("CLI delete", Change::Server(&[&["delete-user", "ana"]])).await;
}

// @lat: [[users#Deleting a user#Deleted in the console]]
#[tokio::test]
async fn deleted_in_the_console_nothing_is_left() {
    let _alone = ALONE.lock().await;
    nothing_is_left_after("console delete", Change::Console(&["delete"])).await;
}

// @lat: [[users#Deleting a user#Changed on the server]]
#[tokio::test]
async fn a_new_password_on_the_server_leaves_nothing() {
    let _alone = ALONE.lock().await;
    let change = Change::Server(&[&["update-user", "ana", "--password", "another-password"]]);
    nothing_is_left_after("CLI password", change).await;
}

#[tokio::test]
async fn new_roles_on_the_server_leave_nothing() {
    let _alone = ALONE.lock().await;
    let change = Change::Server(&[&["update-user", "ana", "--roles", "analyst"]]);
    nothing_is_left_after("CLI demote", change).await;
}

// @lat: [[users#Safety rules#Changes end sign-ins]]
#[tokio::test]
async fn a_new_password_in_the_console_leaves_nothing() {
    let _alone = ALONE.lock().await;
    nothing_is_left_after("console password", Change::Console(&["password"])).await;
}

#[tokio::test]
async fn new_roles_in_the_console_leave_only_the_connections() {
    let _alone = ALONE.lock().await;
    let change = Change::Console(&["demote"]);
    only_left_after("console demote", change, &["oauth refresh"]).await;
}

/// The admin who changes their own password signs in again, and a copy of
/// their old session can make neither a token nor another admin.
#[tokio::test]
async fn a_stolen_session_ends_with_the_old_password() {
    let _alone = ALONE.lock().await;
    let dir = home();
    let gw = start(dir.path());
    let (stolen, own) = (
        gw.sign_in("ana", PASSWORD).await,
        gw.sign_in("ana", PASSWORD).await,
    );
    next_second().await;
    let new = json!({ "password": "another-password" });
    let (changed, _) = gw.call("PATCH", "/admin/users/ana", &own, new).await;
    assert_eq!(changed, StatusCode::OK);
    let eve = json!({ "username": "eve", "password": PASSWORD, "roles": ["admin"], "org_id": "o" });
    let token = json!({ "kind": "admin", "label": "t", "ttl_seconds": 86_400 });
    for (method, uri, body) in [
        ("GET", "/admin/users", json!({})),
        ("POST", "/admin/users", eve),
        ("POST", "/auth/mcp-token", token),
    ] {
        let (status, _) = gw.call(method, uri, &stolen, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }
    // At once, without waiting for the next second.
    let again = gw.sign_in("ana", "another-password").await;
    assert!(gw.accepts(&again).await, "the new sign-in works");
}

// @lat: [[users#Deleting a user#A new user of the same name]]
#[tokio::test]
async fn a_new_user_of_that_name_on_the_server_revives_nothing() {
    let _alone = ALONE.lock().await;
    let again = Change::Server(&[&["delete-user", "ana"], ADD]);
    nothing_is_left_after("CLI delete + add", again).await;
}

#[tokio::test]
async fn a_new_user_of_that_name_in_the_console_revives_nothing() {
    let _alone = ALONE.lock().await;
    let again = Change::Console(&["delete", "create"]);
    nothing_is_left_after("console delete + create", again).await;
}

/// Consent given by the old user, redeemed once the name is someone else's or
/// the password is new.
#[tokio::test]
async fn a_code_from_before_becomes_no_connection() {
    let _alone = ALONE.lock().await;
    for change in [
        Change::Console(&["delete", "create"]),
        Change::Server(&[&["delete-user", "ana"], ADD]),
        Change::Server(&[&["update-user", "ana", "--password", "another-password"]]),
    ] {
        let dir = home();
        let gw = start(dir.path());
        let (code, other) = (gw.code("ana"), gw.code("ben"));
        next_second().await;
        change.make(&gw, dir.path()).await;
        let (status, body) = gw.redeem(&code).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{change:?}: {body}");
        assert_eq!(gw.redeem(&other).await.0, StatusCode::OK, "{change:?}");
    }
}

/// The gateway takes up old ends of tokens when a broken file is repaired; a
/// connection made after them is not theirs to end.
#[tokio::test]
async fn repairing_the_users_file_keeps_newer_connections() {
    let _alone = ALONE.lock().await;
    let dir = home();
    let users = path(dir.path(), "users.json");
    let mut store = UserStore::load(&users).unwrap();
    store
        .users
        .get_mut("ana")
        .unwrap()
        .end_tokens(now_secs() - 60);
    store.save(&users).unwrap();
    let good = std::fs::read(&users).unwrap();
    let (_, refresh) = start(dir.path()).connect("ana").await;
    std::fs::write(&users, "{").unwrap();
    let gw = start(dir.path());
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::fs::write(&users, good).unwrap();
    tokio::time::sleep(SOON).await;
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh.as_str()),
        ("client_id", CLIENT_ID),
    ];
    assert_eq!(gw.oauth_token(&form).await.0, StatusCode::OK);
}

/// The new user starts afresh: what they get works, also after the gateway
/// noticed the change on the server.
#[tokio::test]
async fn the_new_user_of_that_name_can_work() {
    let _alone = ALONE.lock().await;
    let dir = home();
    let mut gw = start(dir.path());
    let old = gw.sign_in("ana", PASSWORD).await;
    on_the_server(dir.path(), &["delete-user", "ana"]);
    on_the_server(dir.path(), ADD);
    next_second().await;
    let session = gw.sign_in("ana", PASSWORD).await;
    let personal = gw.personal(&session, "use").await;
    tokio::time::sleep(SOON).await;
    let (access, refresh) = gw.connect("ana").await;
    for restarted in [false, true] {
        for token in [&session, &personal, &access] {
            assert!(gw.accepts(token).await, "restarted: {restarted}");
        }
        assert!(!gw.accepts(&old).await, "restarted: {restarted}");
        gw = start(dir.path());
    }
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh.as_str()),
        ("client_id", CLIENT_ID),
    ];
    assert_eq!(gw.oauth_token(&form).await.0, StatusCode::OK);
}

// @lat: [[users#Deleting a user#No new token in the last seconds]]
#[tokio::test]
async fn an_ended_sign_in_makes_no_token_before_the_gateway_notices() {
    let _alone = ALONE.lock().await;
    for change in [
        &["delete-user", "ana"][..],
        &["update-user", "ana", "--password", "another-password"],
    ] {
        let dir = home();
        let gw = start(dir.path());
        let session = gw.sign_in("ana", PASSWORD).await;
        // The follower reads the file as it is now, then not for a while.
        tokio::time::sleep(Duration::from_millis(200)).await;
        on_the_server(dir.path(), change);
        assert!(gw.accepts(&session).await, "the gateway has not noticed");
        let body = json!({ "kind": "use", "label": "t", "ttl_seconds": 86_400 });
        let (status, body) = gw.call("POST", "/auth/mcp-token", &session, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{change:?}: {body}");
    }
}

/// Only a password or other roles end tokens.
#[tokio::test]
async fn an_update_that_changes_nothing_that_matters_ends_nothing() {
    let _alone = ALONE.lock().await;
    let dir = home();
    let gw = start(dir.path());
    let ana = Held::by(&gw, "ana").await;
    next_second().await;
    on_the_server(
        dir.path(),
        &["update-user", "ana", "--roles", "admin", "--org", "other"],
    );
    tokio::time::sleep(SOON).await;
    assert_eq!(ana.left(&gw, Duration::ZERO).await.len(), 7);
}

/// What an old token can still do, not just that it is accepted.
#[tokio::test]
async fn a_deleted_admin_can_do_nothing_with_what_they_kept() {
    let _alone = ALONE.lock().await;
    let dir = home();
    let gw = start(dir.path());
    let session = gw.sign_in("ana", PASSWORD).await;
    let admin = gw.personal(&session, "admin").await;
    next_second().await;
    on_the_server(dir.path(), &["delete-user", "ana"]);
    tokio::time::sleep(SOON).await;
    let user =
        json!({ "username": "eve", "password": PASSWORD, "roles": ["admin"], "org_id": "o" });
    let (create, _) = gw.call("POST", "/admin/users", &admin, user).await;
    let year = json!({ "kind": "use", "label": "t", "ttl_seconds": 86_400 * 366 });
    let (mint, _) = gw.call("POST", "/auth/mcp-token", &session, year).await;
    println!("LEFT | CLI delete, create an admin | running | {create}");
    println!("LEFT | CLI delete, mint for a year | running | {mint}");
    assert_eq!(create, StatusCode::UNAUTHORIZED);
    assert_eq!(mint, StatusCode::UNAUTHORIZED);
}
