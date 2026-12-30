//! Identity providers, end to end against a mock OpenID provider that signs
//! real (Ed25519) tokens: claim presets in JWKS mode and `/auth/me`,
//! "Sign in with ..." creating users, a disabled IdP account losing its AI
//! app connections at the next refresh, and ID-JAG assertions.

use amoeba::auth::claims_map::{ClaimMapping, ClaimSettings, Preset};
use amoeba::auth::jwt::local_engine_with_revocation;
use amoeba::auth::middleware::unified_auth_middleware;
use amoeba::auth::providers::Providers;
use amoeba::auth::revocation::RevocationStore;
use amoeba::auth::users::UserStore;
use amoeba::auth::{AuthMode, JwtEngine};
use amoeba::config::settings::{OAuthSettings, ProviderSettings};
use amoeba::oauth::OAuthServer;
use amoeba::oauth::clients::Client;
use amoeba::oauth::pkce;
use amoeba::routing::{oauth, sign_in};
use amoeba::state::AppState;
use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{Request, StatusCode, header},
    middleware,
    routing::{get, post},
};
use base64::Engine;
use jsonwebtoken::{Algorithm, EncodingKey, Header, Validation, encode};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower::ServiceExt;

const SECRET: &str = "test-identity-secret";
const ORIGIN: &str = "https://gw.example.com";
const CLIENT_ID: &str = "https://claude.ai/oauth/mcp-client.json";
const REDIRECT: &str = "https://claude.ai/api/mcp/auth_callback";
const VERIFIER: &str = "dBjftJeZ4CVP-mJ92K1z9RGeEuR_kZtYbRSkDgdWgJE";
const KID: &str = "test-key";
const IDP_CLIENT: &str = "amoeba";
const COLLEAGUE_TOKEN: &str = "colleague-rt";

// ---- a mock OpenID provider ----

struct Signer {
    key: EncodingKey,
    jwk: Value,
}

fn signer() -> Signer {
    let seed = [7u8; 32];
    // PKCS#8 for an Ed25519 private key: a fixed prefix and the seed.
    let mut der = hex("302e020100300506032b657004220420");
    der.extend_from_slice(&seed);
    let public = ed25519_dalek::SigningKey::from_bytes(&seed)
        .verifying_key()
        .to_bytes();
    Signer {
        key: EncodingKey::from_ed_der(&der),
        jwk: json!({
            "kty": "OKP", "crv": "Ed25519", "alg": "EdDSA", "use": "sig", "kid": KID,
            "x": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(public),
        }),
    }
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn sign(claims: &Value, typ: &str) -> String {
    let header = Header {
        kid: Some(KID.into()),
        typ: Some(typ.into()),
        ..Header::new(Algorithm::EdDSA)
    };
    encode(&header, claims, &signer().key).unwrap()
}

fn now() -> u64 {
    amoeba::auth::issued::now_secs()
}

#[derive(Default)]
struct Idp {
    issuer: String,
    /// The nonce of the sign-in in progress.
    nonce: Option<String>,
    /// The account is disabled: refresh grants fail.
    disabled: bool,
    /// How they fail, if not with `invalid_grant`: another error code, or
    /// "" for a bare error page, such as a proxy's.
    refusal: Option<&'static str>,
    /// The IdP is down: the token endpoint answers 503.
    down: bool,
    realm_roles: Vec<String>,
    sign_ins: usize,
    refreshes: usize,
}

type IdpState = Arc<Mutex<Idp>>;

fn id_token(idp: &Idp, nonce: Option<&str>) -> String {
    let mut claims = json!({
        "iss": idp.issuer, "aud": IDP_CLIENT, "sub": "kc-user-1",
        "preferred_username": "Ana.Silva", "email": "ana@corp.example", "email_verified": true,
        "realm_access": { "roles": idp.realm_roles },
        "iat": now(), "exp": now() + 300,
    });
    if let Some(n) = nonce {
        claims["nonce"] = json!(n);
    }
    sign(&claims, "JWT")
}

async fn idp_token(State(idp): State<IdpState>, body: String) -> axum::response::Response {
    use axum::response::IntoResponse;
    let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect();
    let mut idp = idp.lock().unwrap();
    if idp.down {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match form.get("grant_type").map(String::as_str) {
        Some("authorization_code") => {
            let nonce = idp.nonce.clone();
            idp.sign_ins += 1;
            Json(json!({
                "access_token": "idp-at", "token_type": "Bearer",
                "id_token": id_token(&idp, nonce.as_deref()),
                "refresh_token": format!("idp-rt-sign-in-{}", idp.sign_ins),
            }))
            .into_response()
        }
        // A colleague's, put there by a test: always active.
        Some("refresh_token") if form["refresh_token"] == COLLEAGUE_TOKEN => {
            Json(json!({ "access_token": "idp-at", "token_type": "Bearer" })).into_response()
        }
        Some("refresh_token") if idp.disabled => match idp.refusal {
            Some("") => (StatusCode::FORBIDDEN, "blocked").into_response(),
            code => (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": code.unwrap_or("invalid_grant"),
                    "error_description": "Account disabled",
                })),
            )
                .into_response(),
        },
        Some("refresh_token") => {
            idp.refreshes += 1;
            Json(json!({
                "access_token": "idp-at", "token_type": "Bearer",
                "id_token": id_token(&idp, None),
                "refresh_token": format!("idp-rt-{}", idp.refreshes),
            }))
            .into_response()
        }
        _ => StatusCode::BAD_REQUEST.into_response(),
    }
}

/// Starts the mock IdP and returns its issuer and state.
async fn start_idp() -> (String, IdpState) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let state: IdpState = Arc::new(Mutex::new(Idp {
        issuer: issuer.clone(),
        realm_roles: vec!["analyst".into()],
        ..Default::default()
    }));
    let doc = json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/token"),
        "jwks_uri": format!("{issuer}/jwks"),
        "token_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post"],
    });
    let jwks = json!({ "keys": [signer().jwk] });
    let app = Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(move || async move { Json(doc) }),
        )
        .route("/jwks", get(move || async move { Json(jwks) }))
        .route("/token", post(idp_token))
        .with_state(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (issuer, state)
}

// ---- the gateway ----

struct Gateway {
    app: Router,
    state: Arc<AppState>,
    idp: IdpState,
    _dir: tempfile::TempDir,
}

async fn gateway() -> Gateway {
    unsafe { std::env::set_var("AMOEBA_READINESS_TIMEOUT_MS", "200") };
    let (issuer, idp) = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let services = dir.path().join("services.json");
    std::fs::write(
        &services,
        json!({
            "version": 1,
            "machines": { "local": { "type": "vm", "drivers": ["docker"], "resources": {} } },
            "services": { "finance-db": {
                "placement": { "type": "vm", "ip": "127.0.0.1", "port": 1, "cooldown_seconds": 120 },
                "container": { "image": "none" },
                "permissions": { "read": ["analyst"] }
            } }
        })
        .to_string(),
    )
    .unwrap();
    let users = dir.path().join("users.json");
    let mut store = UserStore::default();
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
    let server = OAuthServer::new(
        &OAuthSettings {
            enabled: true,
            public_url: Some(ORIGIN.into()),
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
    let providers = Providers::new(
        &[ProviderSettings {
            id: "kc".into(),
            name: Some("Keycloak".into()),
            preset: Preset::Keycloak,
            issuer: Some(issuer),
            client_id: Some(IDP_CLIENT.into()),
            client_secret: Some("idp-secret".into()),
            scopes: None,
            allowed_domains: vec!["corp.example".into()],
            allow_any_account: false,
            id_jag_clients: vec![CLIENT_ID.into()],
            claims: ClaimSettings::default(),
        }],
        ORIGIN,
        Some(dir.path()),
    )
    .unwrap()
    .with_active_cache(Duration::ZERO);
    let _ = state.providers.set(Arc::new(providers));

    let signed_in =
        Router::new()
            .route("/me", get(sign_in::me))
            .route_layer(middleware::from_fn_with_state(
                state.clone(),
                unified_auth_middleware,
            ));
    let app = Router::new()
        .route(oauth::METADATA_PATH, get(oauth::metadata))
        .route(
            "/oauth/authorize",
            get(oauth::authorize).post(oauth::authorize_submit),
        )
        .route("/oauth/token", post(oauth::token))
        .route("/oauth/connections", get(oauth::list_connections))
        .route("/auth/providers", get(sign_in::list_providers))
        .route("/auth/oidc/:id/start", get(sign_in::start))
        .route("/auth/oidc/:id/callback", get(sign_in::callback))
        .nest("/auth", signed_in)
        .with_state(state.clone());
    Gateway {
        app,
        state,
        idp,
        _dir: dir,
    }
}

async fn send(app: &Router, req: Request<Body>) -> axum::response::Response {
    app.clone().oneshot(req).await.unwrap()
}

fn get_req(uri: &str) -> Request<Body> {
    Request::builder().uri(uri).body(Body::empty()).unwrap()
}

fn post_form(uri: &str, pairs: &[(&str, &str)]) -> Request<Body> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish();
    Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap()
}

async fn body_json(res: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

fn location(res: &axum::response::Response) -> String {
    res.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_string()
}

fn query_of(url: &str) -> HashMap<String, String> {
    url::Url::parse(url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

/// The IdP side of a sign-in: note the nonce, then come back with a code.
async fn come_back_from_idp(gw: &Gateway, idp_url: &str) -> axum::response::Response {
    let q = query_of(idp_url);
    assert_eq!(q["client_id"], IDP_CLIENT);
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["redirect_uri"], format!("{ORIGIN}/auth/oidc/kc/callback"));
    gw.idp.lock().unwrap().nonce = Some(q["nonce"].clone());
    send(
        &gw.app,
        get_req(&format!(
            "/auth/oidc/kc/callback?code=idp-code&state={}",
            q["state"]
        )),
    )
    .await
}

fn bearer(uri: &str, token: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

// ---- JWKS mode: real IdP tokens ----

fn jwks_engine(preset: Preset, issuer: &str, audience: &str) -> Arc<JwtEngine> {
    let mut validation = Validation::new(Algorithm::EdDSA);
    validation.set_issuer(&[issuer]);
    validation.set_audience(&[audience]);
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);
    let keys: jsonwebtoken::jwk::JwkSet =
        serde_json::from_value(json!({ "keys": [signer().jwk] })).unwrap();
    Arc::new(JwtEngine {
        mode: AuthMode::Jwks {
            jwks_url: "unused".into(),
            cached_keys: Arc::new(tokio::sync::RwLock::new(keys)),
            mapping: Arc::new(ClaimMapping::new(
                preset,
                &ClaimSettings::default(),
                Some(audience),
            )),
        },
        validation,
        revocation_store: Some(RevocationStore::new()),
    })
}

fn me_router(engine: Arc<JwtEngine>) -> (Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let services = dir.path().join("services.json");
    std::fs::write(&services, r#"{"version":1,"machines":{},"services":{}}"#).unwrap();
    let state = AppState::new(
        services.to_str().unwrap(),
        dir.path().join("users.json").to_str().unwrap(),
        engine,
        None,
    );
    let app = Router::new()
        .route("/auth/me", get(sign_in::me))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            unified_auth_middleware,
        ))
        .with_state(state);
    (app, dir)
}

// @lat: [[users#Identity providers#Real IdP tokens are accepted]]
#[tokio::test]
async fn real_idp_tokens_pass_in_jwks_mode_and_show_in_auth_me() {
    // Entra: app roles, oid, tid, uti instead of jti.
    let entra_iss = "https://login.microsoftonline.com/t1/v2.0";
    let (app, _d) = me_router(jwks_engine(Preset::Entra, entra_iss, "api://amoeba"));
    let entra = |aud: &str, iss: &str| {
        sign(
            &json!({
                "iss": iss, "aud": aud, "sub": "pairwise", "oid": "oid-1", "tid": "t1",
                "uti": "u-1", "roles": ["analyst"], "exp": now() + 300,
            }),
            "JWT",
        )
    };
    let res = send(&app, bearer("/auth/me", &entra("api://amoeba", entra_iss))).await;
    assert_eq!(res.status(), StatusCode::OK);
    let me = body_json(res).await;
    assert_eq!(me["sub"], "oid-1");
    assert_eq!(me["roles"], json!(["analyst"]));
    assert_eq!(me["org_id"], "t1");
    assert_eq!(me["jti"], "u-1");
    assert_eq!(me["token"], "identity_provider");
    assert_eq!(me["admin_api"], false);

    // A token for another app, or from another issuer, is refused.
    let res = send(&app, bearer("/auth/me", &entra("api://other", entra_iss))).await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let res = send(
        &app,
        bearer("/auth/me", &entra("api://amoeba", "https://evil.example")),
    )
    .await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // Keycloak: roles nested in realm_access and resource_access.
    let kc_iss = "https://kc.example/realms/corp";
    let (app, _d) = me_router(jwks_engine(Preset::Keycloak, kc_iss, "amoeba"));
    let kc = sign(
        &json!({
            "iss": kc_iss, "aud": ["amoeba", "account"], "sub": "kc-1", "jti": "j-1",
            "realm_access": { "roles": ["analyst"] },
            "resource_access": { "amoeba": { "roles": ["deployer"] } },
            "exp": now() + 300,
        }),
        "JWT",
    );
    let me = body_json(send(&app, bearer("/auth/me", &kc)).await).await;
    assert_eq!(me["roles"], json!(["analyst", "deployer"]));

    // Okta: groups, and no roles claim at all is still a valid token.
    let okta_iss = "https://corp.okta.com/oauth2/default";
    let (app, _d) = me_router(jwks_engine(Preset::Okta, okta_iss, "api://amoeba"));
    let okta = sign(
        &json!({
            "iss": okta_iss, "aud": "api://amoeba", "sub": "ana@corp.example", "uid": "00u1",
            "jti": "AT.1", "groups": ["Everyone", "admin"], "exp": now() + 300,
        }),
        "JWT",
    );
    let me = body_json(send(&app, bearer("/auth/me", &okta)).await).await;
    assert_eq!(me["sub"], "00u1");
    assert_eq!(me["admin_api"], true);
}

/// A `users.json` from before the move to an identity provider ends none of
/// its tokens, which carry no `iat` here: not of a name deleted there, nor of
/// one whose password changed. A disable still counts.
// @lat: [[users#Deleting a user#Not in JWKS mode]]
#[tokio::test]
async fn jwks_tokens_ignore_users_deleted_or_changed_before() {
    let iss = "https://corp.okta.com/oauth2/default";
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    std::fs::write(
        path("services.json"),
        r#"{"version":1,"machines":{},"services":{}}"#,
    )
    .unwrap();
    let mut store = UserStore::default();
    for name in ["gone", "changed", "off"] {
        store
            .add_user(name, "a-long-password", vec![], "org".into())
            .unwrap();
    }
    store.delete_user("gone").unwrap();
    store.users.get_mut("changed").unwrap().end_tokens(now());
    let off = store.users.get_mut("off").unwrap();
    off.disabled =
        serde_json::from_value(json!({ "at": now(), "reason": "admin", "by": "x" })).ok();
    assert!(off.is_disabled());
    store.save(&path("users.json")).unwrap();

    let engine = jwks_engine(Preset::Okta, iss, "api://amoeba");
    let state = AppState::new(
        &path("services.json"),
        &path("users.json"),
        engine.clone(),
        None,
    );
    state.spawn_users_file_follower();
    tokio::time::sleep(Duration::from_millis(300)).await;
    for (name, accepted) in [("gone", true), ("changed", true), ("off", false)] {
        let token = sign(
            &json!({
                "iss": iss, "aud": "api://amoeba", "sub": name, "uid": name,
                "jti": name, "groups": ["Everyone"], "exp": now() + 300,
            }),
            "JWT",
        );
        assert_eq!(
            engine.verify_token(&token).await.is_ok(),
            accepted,
            "{name}"
        );
    }
}

// ---- Sign in with ... ----

// @lat: [[users#Identity providers#Sign-in creates the user]]
#[tokio::test]
async fn console_sign_in_creates_the_user_once() {
    let gw = gateway().await;
    let list = body_json(send(&gw.app, get_req("/auth/providers")).await).await;
    assert_eq!(list["providers"][0]["id"], "kc");
    assert_eq!(list["providers"][0]["name"], "Keycloak");

    let res = send(&gw.app, get_req("/auth/oidc/kc/start")).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let idp_url = location(&res);
    assert!(idp_url.starts_with(&gw.idp.lock().unwrap().issuer));
    let res = come_back_from_idp(&gw, &idp_url).await;
    let back = location(&res);
    let token = back
        .strip_prefix("/#amoeba_token=")
        .and_then(|r| r.split('&').next())
        .unwrap_or_else(|| panic!("no token in {back}"));

    // Created with the IdP's roles, linked to the IdP account, no password.
    let store = UserStore::load(&gw.state.users_file).unwrap();
    let user = &store.users["ana.silva"];
    assert_eq!(user.roles, ["analyst"]);
    assert_eq!(user.idp.as_ref().unwrap().subject, "kc-user-1");
    assert!(user.password_hash.is_empty());

    let me = body_json(send(&gw.app, bearer("/auth/me", token)).await).await;
    assert_eq!(me["sub"], "ana.silva");
    assert_eq!(me["provider"], "kc");
    assert_eq!(me["token"], "sign_in");

    // The second sign-in finds the same user and takes the IdP's new roles.
    gw.idp.lock().unwrap().realm_roles = vec!["analyst".into(), "deployer".into()];
    let res = send(&gw.app, get_req("/auth/oidc/kc/start")).await;
    let res = come_back_from_idp(&gw, &location(&res)).await;
    assert!(location(&res).starts_with("/#amoeba_token="));
    let store = UserStore::load(&gw.state.users_file).unwrap();
    assert_eq!(store.users.len(), 2);
    assert_eq!(store.users["ana.silva"].roles, ["analyst", "deployer"]);

    // A state is used once.
    let res = send(
        &gw.app,
        get_req("/auth/oidc/kc/callback?code=x&state=made-up"),
    )
    .await;
    assert!(location(&res).starts_with("/#amoeba_error="));
}

// @lat: [[users#Identity providers#Sign-in never takes over a local user]]
#[tokio::test]
async fn sign_in_never_takes_over_a_local_user() {
    let gw = gateway().await;
    let mut store = UserStore::load(&gw.state.users_file).unwrap();
    store
        .add_user(
            "ana.silva",
            "pw-123456789",
            vec!["admin".into()],
            "org_hq".into(),
        )
        .unwrap();
    store.save(&gw.state.users_file).unwrap();

    let res = send(&gw.app, get_req("/auth/oidc/kc/start")).await;
    let res = come_back_from_idp(&gw, &location(&res)).await;
    let back = location(&res);
    assert!(back.starts_with("/#amoeba_error="), "{back}");
    let store = UserStore::load(&gw.state.users_file).unwrap();
    assert!(store.users["ana.silva"].idp.is_none());
}

/// Connects Claude through "Sign in with Keycloak" on the consent page and
/// returns `(access, refresh)`.
async fn connect_with_idp(gw: &Gateway) -> (String, String) {
    let code = oauth_code_with_idp(gw).await;
    let res = redeem_code(gw, &code).await;
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    (
        body["access_token"].as_str().unwrap().to_string(),
        body["refresh_token"].as_str().unwrap().to_string(),
    )
}

/// Approves the connection with the IdP and returns the code, unredeemed.
async fn oauth_code_with_idp(gw: &Gateway) -> String {
    let challenge = pkce::s256(VERIFIER);
    let resource = format!("{ORIGIN}/v1/finance-db/");
    let res = send(
        &gw.app,
        post_form(
            "/oauth/authorize",
            &[
                ("response_type", "code"),
                ("client_id", CLIENT_ID),
                ("redirect_uri", REDIRECT),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("state", "xyz"),
                ("resource", &resource),
                ("decision", "idp:kc"),
            ],
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let res = come_back_from_idp(gw, &location(&res)).await;
    let back = location(&res);
    assert!(back.starts_with(REDIRECT), "{back}");
    let q = query_of(&back);
    assert_eq!(q["state"], "xyz");
    q["code"].clone()
}

async fn redeem_code(gw: &Gateway, code: &str) -> axum::response::Response {
    send(
        &gw.app,
        post_form(
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", REDIRECT),
                ("client_id", CLIENT_ID),
                ("code_verifier", VERIFIER),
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

// @lat: [[users#Identity providers#Disabled in the IdP ends connections]]
#[tokio::test]
async fn a_user_disabled_in_the_idp_loses_connections_at_the_next_refresh() {
    let gw = gateway().await;
    let page = send(
        &gw.app,
        get_req(&format!(
            "/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&code_challenge={}&code_challenge_method=S256&resource={}",
            urlencode(CLIENT_ID),
            urlencode(REDIRECT),
            pkce::s256(VERIFIER),
            urlencode(&format!("{ORIGIN}/v1/finance-db/"))
        )),
    )
    .await;
    let html = String::from_utf8(
        axum::body::to_bytes(page.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        html.contains(r#"value="idp:kc""#),
        "consent page offers the IdP"
    );

    let console = console_token_of(&console_sign_in(&gw).await);
    let (access, refresh_token) = connect_with_idp(&gw).await;
    let claims = amoeba::oauth::verify_access_token(SECRET.as_bytes(), &access).unwrap();
    assert_eq!(claims.sub, "ana.silva");
    assert_eq!(claims.roles, ["analyst"]);

    // Active: the refresh asks the IdP and goes through.
    let res = refresh(&gw, &refresh_token).await;
    assert_eq!(res.status(), StatusCode::OK);
    let refresh_token = body_json(res).await["refresh_token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(gw.idp.lock().unwrap().refreshes, 1);

    // The IdP is down: try again later, the connection stays.
    gw.idp.lock().unwrap().down = true;
    let res = refresh(&gw, &refresh_token).await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body_json(res).await["error"], "temporarily_unavailable");
    gw.idp.lock().unwrap().down = false;

    // Disabled in the IdP: the same refresh token is refused and the
    // connection is gone.
    gw.idp.lock().unwrap().disabled = true;
    let res = refresh(&gw, &refresh_token).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(res).await["error"], "invalid_grant");
    let conns = body_json(send(&gw.app, get_req("/oauth/connections")).await).await;
    assert_eq!(conns["connections"], json!([]));
    // Its last access token is revoked too, and so is the person's other
    // access, without waiting for the next check.
    assert!(gw.state.jwt_engine.verify_token(&access).await.is_err());
    assert!(gw.state.jwt_engine.verify_token(&console).await.is_err());
    assert!(ana(&gw).is_disabled());
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

// ---- ID-JAG ----

fn id_jag(gw: &Gateway, jti: &str, client: &str, typ: &str) -> String {
    let issuer = gw.idp.lock().unwrap().issuer.clone();
    sign(
        &json!({
            "iss": issuer, "aud": ORIGIN, "sub": "kc-user-1", "client_id": client,
            "email": "ana@corp.example", "preferred_username": "ana.silva",
            "resource": format!("{ORIGIN}/v1/finance-db/"), "scope": "mcp",
            "jti": jti, "iat": now(), "exp": now() + 300,
        }),
        typ,
    )
}

async fn redeem(gw: &Gateway, assertion: &str) -> axum::response::Response {
    send(
        &gw.app,
        post_form(
            "/oauth/token",
            &[
                ("grant_type", amoeba::oauth::id_jag::GRANT_TYPE),
                ("assertion", assertion),
                ("client_id", CLIENT_ID),
            ],
        ),
    )
    .await
}

// @lat: [[oauth#ID-JAG]]
#[tokio::test]
async fn id_jag_assertions_get_an_access_token_without_consent() {
    let gw = gateway().await;
    let meta = body_json(send(&gw.app, get_req(oauth::METADATA_PATH)).await).await;
    assert!(
        meta["grant_types_supported"]
            .as_array()
            .unwrap()
            .contains(&json!(amoeba::oauth::id_jag::GRANT_TYPE))
    );

    let res = redeem(&gw, &id_jag(&gw, "a-1", CLIENT_ID, "oauth-id-jag+jwt")).await;
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    assert!(body.get("refresh_token").is_none(), "no refresh token");
    let claims = amoeba::oauth::verify_access_token(
        SECRET.as_bytes(),
        body["access_token"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(claims.sub, "ana.silva");
    assert_eq!(
        claims.resource.as_deref(),
        Some("https://gw.example.com/v1/finance-db/")
    );
    // The user was created, and the connection is listed for admins.
    assert!(
        UserStore::load(&gw.state.users_file).unwrap().users["ana.silva"]
            .idp
            .is_some()
    );
    let conns = body_json(send(&gw.app, get_req("/oauth/connections")).await).await;
    assert_eq!(conns["connections"].as_array().unwrap().len(), 1);
}

// @lat: [[oauth#ID-JAG#Assertions are checked]]
#[tokio::test]
async fn id_jag_assertions_are_checked() {
    let gw = gateway().await;
    let ok = id_jag(&gw, "b-1", CLIENT_ID, "oauth-id-jag+jwt");
    assert_eq!(redeem(&gw, &ok).await.status(), StatusCode::OK);
    // Used once.
    let res = redeem(&gw, &ok).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(res).await["error"], "invalid_grant");
    // A plain ID token is not an ID-JAG.
    let res = redeem(&gw, &id_jag(&gw, "b-2", CLIENT_ID, "JWT")).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    // A client the admin did not allow.
    let res = redeem(
        &gw,
        &id_jag(
            &gw,
            "b-3",
            "https://other.example/client",
            "oauth-id-jag+jwt",
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    // Signed by someone else.
    let issuer = gw.idp.lock().unwrap().issuer.clone();
    let forged = {
        let mut der = hex("302e020100300506032b657004220420");
        der.extend_from_slice(&[9u8; 32]);
        encode(
            &Header {
                kid: Some(KID.into()),
                typ: Some("oauth-id-jag+jwt".into()),
                ..Header::new(Algorithm::EdDSA)
            },
            &json!({
                "iss": issuer, "aud": ORIGIN, "sub": "kc-user-1", "client_id": CLIENT_ID,
                "jti": "b-4", "iat": now(), "exp": now() + 300,
            }),
            &EncodingKey::from_ed_der(&der),
        )
        .unwrap()
    };
    let res = redeem(&gw, &forged).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    // Unknown issuer.
    let stranger = sign(
        &json!({ "iss": "https://evil.example", "aud": ORIGIN, "sub": "x",
                 "client_id": CLIENT_ID, "jti": "b-5", "exp": now() + 300 }),
        "oauth-id-jag+jwt",
    );
    let res = redeem(&gw, &stranger).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

// ---- disabling a user ----

use amoeba::auth::middleware::require_admin_role;
use amoeba::routing::admin::{disable_user, enable_user, list_users};
use amoeba::routing::auth::issue_mcp_token;

/// `/auth/mcp-token`, `/auth/me` and `/admin/users/...` as the gateway
/// wires them: signed in, and admin-only for the admin API.
fn token_router(gw: &Gateway) -> Router {
    let admin = Router::new()
        .route("/users", get(list_users))
        .route("/users/:username/disable", post(disable_user))
        .route("/users/:username/enable", post(enable_user))
        .route_layer(middleware::from_fn(require_admin_role));
    Router::new()
        .route("/auth/mcp-token", post(issue_mcp_token))
        .route("/auth/me", get(sign_in::me))
        .nest("/admin", admin)
        .route_layer(middleware::from_fn_with_state(
            gw.state.clone(),
            unified_auth_middleware,
        ))
        .with_state(gw.state.clone())
}

async fn mint(app: &Router, console: &str, kind: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri("/auth/mcp-token")
        .header(header::AUTHORIZATION, format!("Bearer {console}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "ttl_seconds": 86_400, "kind": kind, "label": kind }).to_string(),
        ))
        .unwrap();
    let res = send(app, req).await;
    let status = res.status();
    (status, body_json(res).await)
}

async fn me_status(app: &Router, token: &str) -> StatusCode {
    send(app, bearer("/auth/me", token)).await.status()
}

async fn admin_post(app: &Router, uri: &str, token: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let res = send(app, req).await;
    let status = res.status();
    (status, body_json(res).await)
}

/// Console sign-in of the mock IdP's user, `ana.silva`.
async fn console_sign_in(gw: &Gateway) -> axum::response::Response {
    let res = send(&gw.app, get_req("/auth/oidc/kc/start")).await;
    come_back_from_idp(gw, &location(&res)).await
}

fn console_token_of(res: &axum::response::Response) -> String {
    let back = location(res);
    back.strip_prefix("/#amoeba_token=")
        .and_then(|r| r.split('&').next())
        .unwrap_or_else(|| panic!("no token in {back}"))
        .to_string()
}

/// A local admin's console token, as `/auth/login` issues it.
fn local_admin_token(gw: &Gateway) -> String {
    gw.state
        .jwt_engine
        .issue_token(
            "admin",
            Some("org_hq"),
            &["admin".into()],
            Duration::from_secs(3600),
        )
        .unwrap()
}

/// A token as gateways before `iat` issued them.
fn legacy_token(sub: &str, roles: &[&str]) -> String {
    let claims = json!({
        "sub": sub, "org_id": "org_hq", "roles": roles,
        "exp": now() + 3600, "jti": format!("legacy-{sub}"),
    });
    encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &EncodingKey::from_secret(SECRET.as_bytes()).unwrap(),
    )
    .unwrap()
}

fn users_file(gw: &Gateway) -> String {
    gw._dir
        .path()
        .join("users.json")
        .to_str()
        .unwrap()
        .to_string()
}

/// Waits for the next second, so a fresh token's `iat` is past a cutoff.
async fn next_second() {
    let start = now();
    while now() == start {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// @lat: [[users#Disabling a user#Every token ends at once]]
#[tokio::test]
async fn disabling_a_user_ends_every_token_they_hold() {
    let gw = gateway().await;
    gw.idp.lock().unwrap().realm_roles = vec!["admin".into(), "analyst".into()];
    let app = token_router(&gw);
    let console = console_token_of(&console_sign_in(&gw).await);
    let mut tokens = vec![("console", console.clone())];
    for kind in ["use", "deploy", "admin"] {
        let (status, body) = mint(&app, &console, kind).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        tokens.push((kind, body["token"].as_str().unwrap().to_string()));
    }
    let caller = gw.state.jwt_engine.verify_token(&console).await.unwrap();
    let delegated =
        amoeba::auth::delegation::issue(&caller, "reports", &["finance-db".into()]).unwrap();
    let (access, refresh_token) = connect_with_idp(&gw).await;
    // The unrelated admin and an app's service token.
    let admin = local_admin_token(&gw);
    let (service, _) = gw
        .state
        .jwt_engine
        .issue_service_token(
            "mcp:reports",
            Some("org_hq"),
            &["analyst".into()],
            Duration::from_secs(3600),
            false,
        )
        .unwrap();
    for (kind, token) in &tokens {
        assert_eq!(
            me_status(&app, token).await,
            StatusCode::OK,
            "{kind} before"
        );
    }

    let (status, body) = admin_post(&app, "/admin/users/ana.silva/disable", &admin).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["disabled"], true);
    assert_eq!(body["personal_tokens_revoked"], 3);
    assert_eq!(body["connections_revoked"], 1);

    for (kind, token) in &tokens {
        assert_eq!(
            me_status(&app, token).await,
            StatusCode::UNAUTHORIZED,
            "{kind} after"
        );
    }
    for token in [&delegated, &access] {
        assert!(gw.state.jwt_engine.verify_token(token).await.is_err());
    }
    // No new token: personal, refresh, or a new sign-in with the IdP.
    assert_eq!(
        mint(&app, &console, "use").await.0,
        StatusCode::UNAUTHORIZED
    );
    let res = refresh(&gw, &refresh_token).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let res = console_sign_in(&gw).await;
    assert!(
        !location(&res).starts_with("/#amoeba_token="),
        "{}",
        location(&res)
    );
    assert!(
        gw.state
            .providers
            .get()
            .unwrap()
            .sessions
            .get("ana.silva")
            .is_none()
    );
    assert!(
        gw.state
            .issued_tokens
            .list_personal(Some("ana.silva"))
            .await
            .is_empty()
    );

    // Saved, and shown on the Users page.
    let saved = UserStore::load(&users_file(&gw)).unwrap();
    assert!(saved.users["ana.silva"].is_disabled());
    let res = send(&app, bearer("/admin/users", &admin)).await;
    let users = body_json(res).await["users"].clone();
    let ana = users
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["username"] == "ana.silva")
        .unwrap();
    assert_eq!(ana["disabled"], true);

    // Others are untouched.
    assert_eq!(me_status(&app, &admin).await, StatusCode::OK);
    assert!(gw.state.jwt_engine.verify_token(&service).await.is_ok());
}

// @lat: [[users#Disabling a user#Enabling again keeps old tokens dead]]
#[tokio::test]
async fn enabling_a_user_again_keeps_their_old_tokens_dead() {
    let gw = gateway().await;
    gw.idp.lock().unwrap().realm_roles = vec!["analyst".into()];
    let app = token_router(&gw);
    let console = console_token_of(&console_sign_in(&gw).await);
    let (_, body) = mint(&app, &console, "use").await;
    let personal = body["token"].as_str().unwrap().to_string();
    let legacy = legacy_token("ana.silva", &["analyst"]);
    let admin = local_admin_token(&gw);
    // A token without `iat` still works for a user never disabled.
    let legacy_admin = legacy_token("admin", &["admin"]);
    assert_eq!(me_status(&app, &legacy).await, StatusCode::OK);

    assert_eq!(
        admin_post(&app, "/admin/users/ana.silva/disable", &admin)
            .await
            .0,
        StatusCode::OK
    );
    // Repeating it is harmless.
    assert_eq!(
        admin_post(&app, "/admin/users/ana.silva/disable", &admin)
            .await
            .0,
        StatusCode::OK
    );
    next_second().await;
    let (status, body) = admin_post(&app, "/admin/users/ana.silva/enable", &admin).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["disabled"], false);
    assert!(!UserStore::load(&users_file(&gw)).unwrap().users["ana.silva"].is_disabled());

    for token in [&console, &personal, &legacy] {
        assert_eq!(me_status(&app, token).await, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(me_status(&app, &legacy_admin).await, StatusCode::OK);
    // A new sign-in works once the clock is past the enable.
    next_second().await;
    let fresh = console_token_of(&console_sign_in(&gw).await);
    assert_eq!(me_status(&app, &fresh).await, StatusCode::OK);
    // Enabling someone who is not disabled changes nothing.
    let (status, _) = admin_post(&app, "/admin/users/ana.silva/enable", &admin).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me_status(&app, &fresh).await, StatusCode::OK);
}

/// The gateway after a restart: a new state from the same `users.json`, and
/// an empty revocation list, as if the revocation file were lost.
fn restarted(gw: &Gateway) -> Arc<AppState> {
    let revocation = RevocationStore::new();
    let engine = Arc::new(local_engine_with_revocation(SECRET, revocation.clone()));
    AppState::new(
        gw._dir.path().join("services.json").to_str().unwrap(),
        &users_file(gw),
        engine,
        Some(revocation),
    )
}

// @lat: [[users#Disabling a user#Survives a restart]]
#[tokio::test]
async fn a_disabled_user_stays_disabled_after_a_restart() {
    let gw = gateway().await;
    gw.idp.lock().unwrap().realm_roles = vec!["analyst".into()];
    let app = token_router(&gw);
    let console = console_token_of(&console_sign_in(&gw).await);
    let (_, body) = mint(&app, &console, "use").await;
    let personal = body["token"].as_str().unwrap().to_string();
    let admin = local_admin_token(&gw);
    let (service, _) = gw
        .state
        .jwt_engine
        .issue_service_token(
            "mcp:reports",
            Some("org_hq"),
            &["analyst".into()],
            Duration::from_secs(3600),
            false,
        )
        .unwrap();
    assert_eq!(
        admin_post(&app, "/admin/users/ana.silva/disable", &admin)
            .await
            .0,
        StatusCode::OK
    );

    let after = restarted(&gw);
    for token in [&console, &personal] {
        assert!(after.jwt_engine.verify_token(token).await.is_err());
    }
    assert!(after.jwt_engine.verify_token(&admin).await.is_ok());

    // An unreadable users.json at startup: who is disabled is unknown, so
    // every user token is refused; service tokens still work.
    std::fs::write(users_file(&gw), "{ not json").unwrap();
    let blind = restarted(&gw);
    assert!(blind.jwt_engine.verify_token(&admin).await.is_err());
    assert!(blind.jwt_engine.verify_token(&service).await.is_ok());
}

/// Makes the next load of `users.json` succeed and the save after it fail,
/// for any user, root included (permissions would not stop root): the file
/// becomes a FIFO that serves its content once, and is a directory by the
/// time the reader sees the end.
#[cfg(unix)]
struct SaveFault {
    path: String,
    content: String,
    server: std::thread::JoinHandle<()>,
}

#[cfg(unix)]
impl SaveFault {
    fn inject(path: &str) -> Self {
        let content = std::fs::read_to_string(path).unwrap();
        std::fs::remove_file(path).unwrap();
        let made = std::process::Command::new("mkfifo").arg(path).status();
        assert!(made.unwrap().success(), "mkfifo {path}");
        let (fifo, served) = (path.to_string(), content.clone());
        let server = std::thread::spawn(move || {
            use std::io::Write;
            // Blocks until the gateway opens the file to read it.
            let mut pipe = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
            pipe.write_all(served.as_bytes()).unwrap();
            std::fs::remove_file(&fifo).unwrap();
            std::fs::create_dir(&fifo).unwrap();
            // Dropping the pipe ends the read, after the swap.
        });
        Self {
            path: path.to_string(),
            content,
            server,
        }
    }

    /// Puts the file back as it was before the failed save.
    fn recover(self) {
        self.server.join().unwrap();
        std::fs::remove_dir(&self.path).unwrap();
        std::fs::write(&self.path, self.content).unwrap();
    }
}

// @lat: [[users#Disabling a user#A failed save still stops the user]]
#[cfg(unix)]
#[tokio::test]
async fn a_disable_that_cannot_be_saved_still_stops_the_user() {
    let gw = gateway().await;
    gw.idp.lock().unwrap().realm_roles = vec!["analyst".into()];
    let app = token_router(&gw);
    let console = console_token_of(&console_sign_in(&gw).await);
    let admin = local_admin_token(&gw);
    let path = users_file(&gw);

    let fault = SaveFault::inject(&path);
    let (status, body) = admin_post(&app, "/admin/users/ana.silva/disable", &admin).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["saved"], false);
    // The user was found, so it was the write that failed, not the read.
    assert_eq!(body["user_found"], true);
    assert_eq!(me_status(&app, &console).await, StatusCode::UNAUTHORIZED);
    fault.recover();
    assert!(!UserStore::load(&path).unwrap().users["ana.silva"].is_disabled());

    // Once writing works again, a retry saves the disable.
    let (status, body) = admin_post(&app, "/admin/users/ana.silva/disable", &admin).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(UserStore::load(&path).unwrap().users["ana.silva"].is_disabled());
    let after = restarted(&gw);
    assert!(after.jwt_engine.verify_token(&console).await.is_err());

    // An enable that cannot be saved leaves the user disabled.
    let fault = SaveFault::inject(&path);
    let (status, body) = admin_post(&app, "/admin/users/ana.silva/enable", &admin).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    fault.recover();
    assert!(UserStore::load(&path).unwrap().users["ana.silva"].is_disabled());
    let cutoff = gw
        .state
        .revocation_store
        .as_ref()
        .unwrap()
        .user_cutoff("ana.silva");
    assert!(cutoff.unwrap().disabled);
}

// @lat: [[users#Disabling a user#Tokens issued while disabled stay dead]]
#[tokio::test]
async fn credentials_created_while_disabled_stay_dead_after_an_enable() {
    let gw = gateway().await;
    gw.idp.lock().unwrap().realm_roles = vec!["analyst".into()];
    let app = token_router(&gw);
    console_sign_in(&gw).await;
    let admin = local_admin_token(&gw);
    let (status, _) = admin_post(&app, "/admin/users/ana.silva/disable", &admin).await;
    assert_eq!(status, StatusCode::OK);
    next_second().await;

    // Requests that passed their checks before the disable finish now: past
    // the guards, so written straight to the stores.
    let roles = ["analyst".to_string()];
    let day = Duration::from_secs(86_400);
    let engine = &gw.state.jwt_engine;
    let (recorded, claims) = engine
        .issue_personal_token("ana.silva", Some("org_hq"), &roles, day, "use")
        .unwrap();
    let disabled_at = UserStore::load(&users_file(&gw)).unwrap().users["ana.silva"]
        .disabled
        .as_ref()
        .map(|d| d.at);
    assert!(claims.iat > disabled_at, "issued after the disable");
    let record = amoeba::auth::issued::IssuedToken {
        jti: claims.jti.clone(),
        service: String::new(),
        label: "raced".into(),
        org_id: claims.org_id.clone(),
        role: "analyst".into(),
        issued_at: now(),
        expires_at: claims.exp as u64,
        sub: Some("ana.silva".into()),
        kind: Some("use".into()),
        request_id_authority: false,
    };
    gw.state.issued_tokens.record(record).await;
    // Signed but never recorded: no `jti` to revoke, only the cutoff stops it.
    let (unrecorded, _) = engine
        .issue_personal_token("ana.silva", Some("org_hq"), &roles, day, "use")
        .unwrap();
    let server = gw.state.oauth.get().unwrap();
    let resource = server.resource_for("finance-db");
    let (raced_refresh, grant) = server.grants.start(
        amoeba::oauth::grants::NewGrant {
            user: "ana.silva",
            client_id: CLIENT_ID,
            client_name: None,
            resource: &resource,
            scope: "mcp",
        },
        86_400,
    );
    let (access, access_claims) = server
        .issue_access_token(
            "ana.silva",
            Some("org_hq"),
            &roles,
            CLIENT_ID,
            &resource,
            "mcp",
        )
        .unwrap();
    server
        .grants
        .record_access_token(&grant, &access_claims.jti, access_claims.exp as u64);

    let raced = [&recorded, &unrecorded, &access];
    for token in raced {
        assert!(engine.verify_token(token).await.is_err(), "while disabled");
    }
    let (status, body) = admin_post(&app, "/admin/users/ana.silva/enable", &admin).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["personal_tokens_revoked"], 1);
    assert_eq!(body["connections_revoked"], 1);
    next_second().await;
    for token in raced {
        assert!(
            engine.verify_token(token).await.is_err(),
            "after the enable"
        );
    }
    let res = refresh(&gw, &raced_refresh).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    // Everything issued after the cutoff works: console, personal, OAuth.
    let console = console_token_of(&console_sign_in(&gw).await);
    let (status, body) = mint(&app, &console, "use").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let personal = body["token"].as_str().unwrap();
    assert_eq!(me_status(&app, personal).await, StatusCode::OK);
    let (access, refresh_token) = connect_with_idp(&gw).await;
    assert!(engine.verify_token(&access).await.is_ok());
    assert_eq!(refresh(&gw, &refresh_token).await.status(), StatusCode::OK);
}

// @lat: [[users#Disabling a user#Admin rules]]
#[tokio::test]
async fn disabling_follows_the_admin_rules() {
    let gw = gateway().await;
    gw.idp.lock().unwrap().realm_roles = vec!["analyst".into()];
    let app = token_router(&gw);
    let console = console_token_of(&console_sign_in(&gw).await);
    let admin = local_admin_token(&gw);

    // Not for non-admins, nor for a `use` token of an admin.
    let (status, _) = admin_post(&app, "/admin/users/admin/disable", &console).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, body) = mint(&app, &admin, "use").await;
    let admin_use = body["token"].as_str().unwrap().to_string();
    let (status, _) = admin_post(&app, "/admin/users/ana.silva/disable", &admin_use).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Not oneself, not an unknown user, not the last enabled admin.
    assert_eq!(
        admin_post(&app, "/admin/users/admin/disable", &admin)
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        admin_post(&app, "/admin/users/nobody/disable", &admin)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        admin_post(&app, "/admin/users/nobody/enable", &admin)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let ops = gw
        .state
        .jwt_engine
        .issue_token(
            "ops",
            Some("org_hq"),
            &["admin".into()],
            Duration::from_secs(3600),
        )
        .unwrap();
    assert_eq!(
        admin_post(&app, "/admin/users/admin/disable", &ops).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(me_status(&app, &admin).await, StatusCode::OK);
}

// @lat: [[users#Disabling a user#Unredeemed OAuth codes end too]]
#[tokio::test]
async fn oauth_codes_from_before_an_enable_cannot_be_redeemed() {
    let gw = gateway().await;
    gw.idp.lock().unwrap().realm_roles = vec!["analyst".into()];
    let app = token_router(&gw);
    let admin = local_admin_token(&gw);
    let before = oauth_code_with_idp(&gw).await;
    let still_disabled = oauth_code_with_idp(&gw).await;
    // Someone else's code, to see it survive.
    let codes = &gw.state.oauth.get().unwrap().codes;
    let code_of = |user: &str| amoeba::oauth::codes::AuthCode {
        user: user.into(),
        client_id: CLIENT_ID.into(),
        client_name: None,
        redirect_uri: REDIRECT.into(),
        code_challenge: pkce::s256(VERIFIER),
        resource: format!("{ORIGIN}/v1/finance-db/"),
        scope: "mcp".into(),
        issued_at: now(),
    };
    let others = codes.issue(code_of("admin")).unwrap();

    let (status, _) = admin_post(&app, "/admin/users/ana.silva/disable", &admin).await;
    assert_eq!(status, StatusCode::OK);
    let res = redeem_code(&gw, &still_disabled).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    // An approval already past its checks issues a code while disabled.
    let during = codes.issue(code_of("ana.silva")).unwrap();
    let (status, _) = admin_post(&app, "/admin/users/ana.silva/enable", &admin).await;
    assert_eq!(status, StatusCode::OK);
    next_second().await;

    for code in [&before, &during] {
        let res = redeem_code(&gw, code).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }
    assert_eq!(redeem_code(&gw, &others).await.status(), StatusCode::OK);
    // A code issued after the enable works.
    let (access, refresh_token) = connect_with_idp(&gw).await;
    assert!(gw.state.jwt_engine.verify_token(&access).await.is_ok());
    assert_eq!(refresh(&gw, &refresh_token).await.status(), StatusCode::OK);
}

// @lat: [[users#Disabling a user#Older invalid usernames can be disabled]]
#[tokio::test]
async fn accounts_with_older_invalid_usernames_can_be_disabled() {
    let gw = gateway().await;
    let app = token_router(&gw);
    let admin = local_admin_token(&gw);
    // As `amoeba-admin add-user` made them before it checked names; one is
    // called what the `reports` app's service tokens are.
    let names = ["si:ti", "mcp:reports"];
    let path = users_file(&gw);
    let mut store = UserStore::load(&path).unwrap();
    for name in names {
        store
            .add_user(
                name,
                "a-long-password",
                vec!["analyst".into()],
                "org_hq".into(),
            )
            .unwrap();
    }
    store.save(&path).unwrap();
    let hour = Duration::from_secs(3600);
    let roles = ["analyst".to_string()];
    let engine = &gw.state.jwt_engine;
    let (service, _) = engine
        .issue_service_token("mcp:reports", Some("org_hq"), &roles, hour, false)
        .unwrap();
    let mut tokens = Vec::new();
    for name in names {
        let token = engine
            .issue_token(name, Some("org_hq"), &roles, hour)
            .unwrap();
        assert_eq!(me_status(&app, &token).await, StatusCode::OK, "{name}");
        let uri = format!("/admin/users/{name}/disable");
        let (status, body) = admin_post(&app, &uri, &admin).await;
        assert_eq!(status, StatusCode::OK, "{name}: {body}");
        tokens.push(token);
    }
    let after = restarted(&gw);
    for token in &tokens {
        assert_eq!(me_status(&app, token).await, StatusCode::UNAUTHORIZED);
        assert!(after.jwt_engine.verify_token(token).await.is_err());
    }
    // The app's service token is not the user's, whatever the name.
    assert!(engine.verify_token(&service).await.is_ok());
    assert!(after.jwt_engine.verify_token(&service).await.is_ok());

    let (status, _) = admin_post(&app, "/admin/users/si:ti/enable", &admin).await;
    assert_eq!(status, StatusCode::OK);
    next_second().await;
    let fresh = engine
        .issue_token("si:ti", Some("org_hq"), &roles, hour)
        .unwrap();
    assert_eq!(me_status(&app, &fresh).await, StatusCode::OK);
    assert_eq!(me_status(&app, &tokens[0]).await, StatusCode::UNAUTHORIZED);
}

// @lat: [[users#Disabling a user#A disable during an enable wins]]
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disable_during_an_enable_is_not_undone() {
    let gw = gateway().await;
    gw.idp.lock().unwrap().realm_roles = vec!["analyst".into()];
    console_sign_in(&gw).await;
    gw.state.disable_user("ana.silva", "t").await.unwrap();
    // A token to revoke makes the enable write issued_tokens.tmp. As a FIFO
    // that write blocks: the enable has saved, but is not finished.
    let token = amoeba::auth::issued::IssuedToken {
        jti: "raced".into(),
        service: String::new(),
        label: "raced".into(),
        org_id: None,
        role: "analyst".into(),
        issued_at: now(),
        expires_at: now() + 3600,
        sub: Some("ana.silva".into()),
        kind: Some("use".into()),
        request_id_authority: false,
    };
    gw.state.issued_tokens.record(token).await;
    let fifo = gw._dir.path().join("issued_tokens.tmp");
    let made = std::process::Command::new("mkfifo").arg(&fifo).status();
    assert!(made.unwrap().success());
    let path = users_file(&gw);
    let saved_disabled = || {
        let store = UserStore::load(&path).unwrap();
        store.users["ana.silva"].is_disabled()
    };
    let state = gw.state.clone();
    let enable = tokio::spawn(async move { state.enable_user("ana.silva", "t").await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while saved_disabled() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the enable saved");
    let state = gw.state.clone();
    let disable = tokio::spawn(async move { state.disable_user("ana.silva", "t").await });
    // Time for the disable to overtake the enable, if it can.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let release = tokio::task::spawn_blocking(move || std::fs::read_to_string(fifo));
    release.await.unwrap().unwrap();
    enable.await.unwrap().unwrap();
    disable.await.unwrap().unwrap();

    assert!(saved_disabled());
    let cutoffs = gw.state.revocation_store.as_ref().unwrap();
    assert!(cutoffs.user_cutoff("ana.silva").unwrap().disabled);
}

// @lat: [[users#Disabling a user#An enable cuts off to the moment it happens]]
#[tokio::test]
async fn an_enable_that_waited_cuts_off_tokens_signed_meanwhile() {
    let gw = gateway().await;
    gw.idp.lock().unwrap().realm_roles = vec!["analyst".into()];
    console_sign_in(&gw).await;
    gw.state.disable_user("ana.silva", "t").await.unwrap();
    let guard = amoeba::routing::admin::users_lock().lock().await;
    let state = gw.state.clone();
    let enable = tokio::spawn(async move { state.enable_user("ana.silva", "t").await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    next_second().await;
    let engine = &gw.state.jwt_engine;
    let sign = || {
        let hour = Duration::from_secs(3600);
        let roles = ["analyst".to_string()];
        engine
            .issue_token("ana.silva", Some("org_hq"), &roles, hour)
            .unwrap()
    };
    let meanwhile = sign();
    drop(guard);
    enable.await.unwrap().unwrap();
    next_second().await;
    assert!(engine.verify_token(&meanwhile).await.is_err());
    assert!(engine.verify_token(&sign()).await.is_ok());
}

// @lat: [[users#Disabling a user#A write cut short keeps the last saved users]]
#[cfg(unix)]
#[tokio::test]
async fn a_write_cut_short_keeps_the_last_saved_users() {
    use std::os::unix::fs::PermissionsExt;
    let gw = gateway().await;
    let path = users_file(&gw);
    let mut store = UserStore::load(&path).unwrap();
    for i in 0..12 {
        let mut user = store.users["admin"].clone();
        user.roles = vec!["analyst".into()];
        store.users.insert(format!("user{i}"), user);
    }
    store.save(&path).unwrap();
    gw.state.disable_user("user1", "t").await.unwrap();
    let before = std::fs::read(&path).unwrap();
    assert!(before.len() > 1024, "longer than the limit below");
    // A 1 KiB file size limit stands for a disk that fills up. It needs its
    // own process; the CLI saves with the same UserStore::save.
    let out = std::process::Command::new("bash")
        .args(["-c", "trap '' XFSZ; ulimit -f 1; exec \"$@\"", "_"])
        .arg(env!("CARGO_BIN_EXE_amoeba-admin"))
        .args(["add-user", "budi", "a-long-password", "--roles", "analyst"])
        .args(["--org", "org_hq", "--users-file", &path])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        std::fs::read(&path).unwrap() == before,
        "users.json changed"
    );
    let left: Vec<_> = std::fs::read_dir(gw._dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with("users.json."))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let after = restarted(&gw);
    let cutoffs = after.revocation_store.as_ref().unwrap();
    assert!(cutoffs.user_cutoff("user1").unwrap().disabled);
}

/// `amoeba-admin` stopped between reading and writing `users.json`: its read
/// comes from a FIFO, and it holds the lock until it is fed or killed.
#[cfg(unix)]
struct CliMidChange {
    cli: std::process::Child,
    pipe: std::fs::File,
    content: Vec<u8>,
}

#[cfg(unix)]
impl CliMidChange {
    fn start(path: &str, args: &[&str]) -> Self {
        let content = std::fs::read(path).unwrap();
        // Swapped in by renames, so the gateway never sees the file missing.
        let (fifo, copy) = (format!("{path}.fifo"), format!("{path}.copy"));
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(made.unwrap().success());
        std::fs::write(&copy, &content).unwrap();
        std::fs::rename(&fifo, path).unwrap();
        let cli = std::process::Command::new(env!("CARGO_BIN_EXE_amoeba-admin"))
            .args(args)
            .args(["--users-file", path])
            .spawn()
            .unwrap();
        // Opens once the CLI opened it to read.
        let pipe = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        std::fs::rename(&copy, path).unwrap();
        Self { cli, pipe, content }
    }

    fn finish(mut self) {
        std::io::Write::write_all(&mut self.pipe, &self.content).unwrap();
        drop(self.pipe);
        assert!(self.cli.wait().unwrap().success());
    }

    fn kill(mut self) {
        self.cli.kill().unwrap();
        self.cli.wait().unwrap();
    }
}

// @lat: [[users#Changes from two processes#A CLI change and a disable are both kept]]
#[cfg(unix)]
#[tokio::test]
async fn a_cli_change_and_a_disable_are_both_kept() {
    let gw = gateway().await;
    gw.idp.lock().unwrap().realm_roles = vec!["analyst".into()];
    let token = console_token_of(&console_sign_in(&gw).await);
    let path = users_file(&gw);
    // The CLI has read ana as enabled when the disable arrives.
    let cli = CliMidChange::start(&path, &["update-user", "ana.silva", "--org", "org_cli"]);
    let state = gw.state.clone();
    let disable = tokio::spawn(async move { state.disable_user("ana.silva", "t").await });
    // Time for the disable to save in between, if it can.
    tokio::time::sleep(Duration::from_millis(300)).await;
    cli.finish();
    disable.await.unwrap().unwrap();

    let ana = UserStore::load(&path).unwrap().users["ana.silva"].clone();
    assert!(ana.is_disabled(), "the CLI undid the disable");
    assert_eq!(ana.org_id, "org_cli", "the disable undid the CLI's change");
    assert!(gw.state.jwt_engine.verify_token(&token).await.is_err());
    let after = restarted(&gw);
    assert!(after.jwt_engine.verify_token(&token).await.is_err());
}

// @lat: [[users#Changes from two processes#Many changes at once are all kept]]
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_changes_from_two_processes_are_all_kept() {
    let gw = gateway().await;
    let path = users_file(&gw);
    let mut store = UserStore::load(&path).unwrap();
    let names: Vec<String> = (0..12).map(|i| format!("user{i}")).collect();
    for name in &names {
        let mut user = store.users["admin"].clone();
        user.roles = vec!["analyst".into()];
        store.users.insert(name.clone(), user);
    }
    store.save(&path).unwrap();
    let mut work = tokio::task::JoinSet::new();
    for name in names.clone() {
        let (state, user) = (gw.state.clone(), name.clone());
        work.spawn(async move { state.disable_user(&user, "t").await.is_ok() });
        let path = path.clone();
        work.spawn_blocking(move || {
            std::process::Command::new(env!("CARGO_BIN_EXE_amoeba-admin"))
                .args(["update-user", &name, "--org", "org_cli"])
                .args(["--users-file", &path])
                .status()
                .unwrap()
                .success()
        });
    }
    assert!(work.join_all().await.into_iter().all(|ok| ok));
    let store = UserStore::load(&path).unwrap();
    for name in &names {
        let user = &store.users[name];
        assert!(user.is_disabled(), "{name}: disable lost");
        assert_eq!(user.org_id, "org_cli", "{name}: CLI change lost");
    }
}

// @lat: [[users#Changes from two processes#A held lock times out]]
#[cfg(unix)]
#[tokio::test]
async fn a_held_users_lock_times_out_without_a_write() {
    use amoeba::auth::users::{USERS_LOCK_TIMEOUT, UsersFileLock};
    let gw = gateway().await;
    gw.idp.lock().unwrap().realm_roles = vec!["analyst".into()];
    let token = console_token_of(&console_sign_in(&gw).await);
    let app = token_router(&gw);
    let admin = local_admin_token(&gw);
    let path = users_file(&gw);
    let before = std::fs::read(&path).unwrap();
    // Another test spawning a process can share this lock for an instant.
    let soon = std::time::Instant::now() + Duration::from_secs(1);
    let held = UsersFileLock::acquire_until(&path, soon)
        .await
        .expect("free");

    let start = std::time::Instant::now();
    let cli = std::process::Command::new(env!("CARGO_BIN_EXE_amoeba-admin"))
        .args(["update-user", "ana.silva", "--org", "org_cli"])
        .args(["--users-file", &path])
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Queued ahead of the disable: they must not each add their own wait.
    let mut queued = tokio::task::JoinSet::new();
    for _ in 0..4 {
        let state = gw.state.clone();
        queued.spawn(async move { state.enable_user("ana.silva", "t").await.is_err() });
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (state, uri) = (app.clone(), "/admin/users/ana.silva/disable");
    let caller = admin.clone();
    let disable = tokio::spawn(async move { admin_post(&state, uri, &caller).await });
    // This runtime has one thread: a wait that blocked it would stop this.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(me_status(&app, &admin).await, StatusCode::OK);
    assert!(start.elapsed() < Duration::from_secs(2), "the wait blocked");
    assert!(!disable.is_finished());

    let (status, body) = disable.await.unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["saved"], json!(false), "{body}");
    assert!(start.elapsed() < USERS_LOCK_TIMEOUT + Duration::from_secs(3));
    assert!(queued.join_all().await.into_iter().all(|refused| refused));
    let out = tokio::task::spawn_blocking(move || cli.wait_with_output());
    let out = out.await.unwrap().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("another process"), "{err}");

    // Nothing written, nothing left behind, and the user is stopped.
    assert!(std::fs::read(&path).unwrap() == before);
    let left = std::fs::read_dir(gw._dir.path()).unwrap();
    let left = left.map(|e| e.unwrap().file_name().into_string().unwrap());
    assert_eq!(left.filter(|n| n.starts_with("users.json.")).count(), 0);
    assert_eq!(me_status(&app, &token).await, StatusCode::UNAUTHORIZED);

    // Once it is free, the same request saves the disable.
    drop(held);
    let (status, _) = admin_post(&app, uri, &admin).await;
    assert_eq!(status, StatusCode::OK);
    assert!(UserStore::load(&path).unwrap().users["ana.silva"].is_disabled());
}

// @lat: [[users#Changes from two processes#A dead holder does not keep the lock]]
#[cfg(unix)]
#[tokio::test]
async fn a_killed_cli_releases_the_users_lock() {
    use amoeba::auth::users::UsersFileLock;
    let gw = gateway().await;
    gw.idp.lock().unwrap().realm_roles = vec!["analyst".into()];
    console_sign_in(&gw).await;
    let path = users_file(&gw);
    let cli = CliMidChange::start(&path, &["update-user", "ana.silva", "--org", "org_cli"]);
    assert!(UsersFileLock::try_acquire(&path).unwrap().is_none(), "held");
    cli.kill();
    gw.state.disable_user("ana.silva", "t").await.unwrap();
    let ana = UserStore::load(&path).unwrap().users["ana.silva"].clone();
    assert!(ana.is_disabled());
    assert_ne!(ana.org_id, "org_cli");
}

// ---- people who left ----

use amoeba::auth::idp_sessions::IdpSessions;
use amoeba::auth::users::{DisableReason, IdpLink, User};
use amoeba::lifecycle::leaver::{self, Outcome};
use amoeba::state::LeaverChange;

fn ana(gw: &Gateway) -> User {
    UserStore::load(&users_file(gw)).unwrap().users["ana.silva"].clone()
}

/// Checks everyone once; what came of Ana, if they were asked about.
async fn check_ana(gw: &Gateway) -> Option<Outcome> {
    leaver::sweep(&gw.state).await.unwrap().remove("ana.silva")
}

fn idp_sessions(gw: &Gateway) -> &IdpSessions {
    &gw.state.providers.get().unwrap().sessions
}

async fn personal_token(app: &Router, console: &str) -> String {
    let (status, body) = mint(app, console, "use").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["token"].as_str().unwrap().to_string()
}

async fn accepted(gw: &Gateway, token: &str) -> bool {
    gw.state.jwt_engine.verify_token(token).await.is_ok()
}

/// Someone else who signs in with the same IdP and stays; their token.
fn add_colleague(gw: &Gateway) -> String {
    let roles = vec!["analyst".to_string()];
    let mut store = UserStore::load(&users_file(gw)).unwrap();
    store
        .add_user("budi", "a-long-password", roles.clone(), "org_hq".into())
        .unwrap();
    store.users.get_mut("budi").unwrap().idp = Some(IdpLink {
        provider: "kc".into(),
        subject: "kc-user-2".into(),
    });
    store.save(&users_file(gw)).unwrap();
    idp_sessions(gw).set("budi", "kc", COLLEAGUE_TOKEN);
    gw.state
        .jwt_engine
        .issue_token("budi", Some("org_hq"), &roles, Duration::from_secs(3600))
        .unwrap()
}

// @lat: [[users#People who left#Every credential ends]]
#[tokio::test]
async fn a_leaver_loses_every_credential_at_the_next_check() {
    let gw = gateway().await;
    gw.idp.lock().unwrap().realm_roles = vec!["admin".into(), "analyst".into()];
    let app = token_router(&gw);
    let engine = &gw.state.jwt_engine;
    let console = console_token_of(&console_sign_in(&gw).await);
    let caller = engine.verify_token(&console).await.unwrap();
    let mut tokens = vec![
        console.clone(),
        amoeba::auth::delegation::issue(&caller, "reports", &["finance-db".into()]).unwrap(),
    ];
    for kind in ["use", "deploy", "admin"] {
        let (_, body) = mint(&app, &console, kind).await;
        tokens.push(body["token"].as_str().unwrap().to_string());
    }
    let (access, refresh_token) = connect_with_idp(&gw).await;
    tokens.push(access);
    // Not theirs: a colleague's, a local admin's and an app's.
    let hour = Duration::from_secs(3600);
    let roles = ["analyst".to_string()];
    let (service, _) = engine
        .issue_service_token("mcp:reports", Some("org_hq"), &roles, hour, false)
        .unwrap();
    let others = [add_colleague(&gw), local_admin_token(&gw), service];

    // While the IdP knows them nothing changes, check after check.
    for _ in 0..2 {
        let outcomes = leaver::sweep(&gw.state).await.unwrap();
        let everyone: Vec<_> = outcomes.iter().map(|(n, o)| (n.as_str(), o)).collect();
        assert_eq!(
            everyone,
            [("ana.silva", &Outcome::Active), ("budi", &Outcome::Active)]
        );
    }
    for token in tokens.iter().chain(&others) {
        assert!(accepted(&gw, token).await);
    }

    gw.idp.lock().unwrap().disabled = true;
    let outcomes = leaver::sweep(&gw.state).await.unwrap();
    assert_eq!(outcomes["ana.silva"], Outcome::Ended);
    assert_eq!(outcomes["budi"], Outcome::Active);
    for (i, token) in tokens.iter().enumerate() {
        assert!(!accepted(&gw, token).await, "token {i}");
    }
    let (status, _) = mint(&app, &console, "use").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let res = refresh(&gw, &refresh_token).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    for token in &others {
        assert!(accepted(&gw, token).await);
    }

    // On record with its reason, so it holds after a restart.
    let disabled = ana(&gw).disabled.unwrap();
    assert_eq!(disabled.reason, DisableReason::IdpRefused);
    assert_eq!(disabled.by, None);
    let after = restarted(&gw);
    for token in &tokens {
        assert!(after.jwt_engine.verify_token(token).await.is_err());
    }
    // The refused IdP token is gone, and no one asks about them again.
    assert!(idp_sessions(&gw).get("ana.silva").is_none());
    assert_eq!(check_ana(&gw).await, None);
}

// @lat: [[users#People who left#Signing in again restores the account]]
#[tokio::test]
async fn signing_in_again_restores_the_account_but_no_old_token() {
    let gw = gateway().await;
    let app = token_router(&gw);
    let console = console_token_of(&console_sign_in(&gw).await);
    let personal = personal_token(&app, &console).await;
    let (access, refresh_token) = connect_with_idp(&gw).await;
    let before = ana(&gw);
    gw.idp.lock().unwrap().disabled = true;
    assert_eq!(check_ana(&gw).await, Some(Outcome::Ended));

    // Active in the IdP again: nothing comes back until they sign in.
    gw.idp.lock().unwrap().disabled = false;
    assert_eq!(check_ana(&gw).await, None);
    assert!(ana(&gw).is_disabled());

    // The new token works at once, though the cutoff has just moved.
    let fresh = console_token_of(&console_sign_in(&gw).await);
    assert_eq!(me_status(&app, &fresh).await, StatusCode::OK);
    let fresh_personal = personal_token(&app, &fresh).await;
    assert!(accepted(&gw, &fresh_personal).await);
    // The same account, not a second one.
    let after = ana(&gw);
    assert!(!after.is_disabled());
    assert_eq!(after.idp, before.idp);
    assert_eq!(after.roles, before.roles);
    assert_eq!(after.org_id, before.org_id);
    let store = UserStore::load(&users_file(&gw)).unwrap();
    assert_eq!(store.users.len(), 2, "the local admin and Ana");
    for token in [&console, &personal, &access] {
        assert!(!accepted(&gw, token).await);
    }
    let res = refresh(&gw, &refresh_token).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    // They are checked again like anyone else.
    assert_eq!(check_ana(&gw).await, Some(Outcome::Active));

    // An AI app's consent page restores them the same way.
    gw.idp.lock().unwrap().disabled = true;
    assert_eq!(check_ana(&gw).await, Some(Outcome::Ended));
    gw.idp.lock().unwrap().disabled = false;
    let (access, refresh_token) = connect_with_idp(&gw).await;
    assert!(accepted(&gw, &access).await);
    let after = restarted(&gw).jwt_engine.clone();
    assert!(after.verify_token(&access).await.is_ok());
    assert_eq!(refresh(&gw, &refresh_token).await.status(), StatusCode::OK);
    for token in [&fresh, &fresh_personal, &console, &personal] {
        assert!(!accepted(&gw, token).await);
        assert!(after.verify_token(token).await.is_err());
    }
}

/// Such as a second tab, right after the one that brought them back.
#[tokio::test]
async fn a_sign_in_in_the_cutoffs_own_second_gets_a_working_token() {
    let gw = gateway().await;
    console_sign_in(&gw).await;
    gw.state.cut_off_user("ana.silva", false, now());
    let token = console_token_of(&console_sign_in(&gw).await);
    assert!(accepted(&gw, &token).await);
}

// @lat: [[users#People who left#An outage ends no one's access]]
#[tokio::test]
async fn an_outage_ends_no_ones_access() {
    let gw = gateway().await;
    let console = console_token_of(&console_sign_in(&gw).await);
    let (access, _) = connect_with_idp(&gw).await;
    // Disabled too, but the IdP cannot say so now.
    gw.idp.lock().unwrap().disabled = true;
    gw.idp.lock().unwrap().down = true;
    for _ in 0..2 {
        let outcome = check_ana(&gw).await;
        assert!(matches!(outcome, Some(Outcome::Unavailable(_))));
    }
    assert!(accepted(&gw, &console).await);
    assert!(accepted(&gw, &access).await);
    assert!(!ana(&gw).is_disabled());

    gw.idp.lock().unwrap().down = false;
    assert_eq!(check_ana(&gw).await, Some(Outcome::Ended));
}

// @lat: [[users#People who left#A refusal of Amoeba itself ends no one's access]]
#[tokio::test]
async fn a_refusal_of_amoeba_itself_ends_no_ones_access() {
    let gw = gateway().await;
    let console = console_token_of(&console_sign_in(&gw).await);
    let (access, refresh_token) = connect_with_idp(&gw).await;
    gw.idp.lock().unwrap().disabled = true;
    for code in [
        "invalid_client",
        "unauthorized_client",
        "invalid_request",
        "unsupported_grant_type",
        "invalid_scope",
        "server_error",
        "temporarily_unavailable",
        "access_denied",
        "",
    ] {
        gw.idp.lock().unwrap().refusal = Some(code);
        let outcome = check_ana(&gw).await;
        assert!(
            matches!(outcome, Some(Outcome::Unavailable(_))),
            "{code}: {outcome:?}"
        );
        // An AI app is told to try again, and its connection stays.
        let res = refresh(&gw, &refresh_token).await;
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE, "{code}");
    }
    assert!(accepted(&gw, &console).await);
    assert!(accepted(&gw, &access).await);

    // The client secret is fixed, and the person was never gone.
    gw.idp.lock().unwrap().disabled = false;
    assert_eq!(check_ana(&gw).await, Some(Outcome::Active));
    assert_eq!(refresh(&gw, &refresh_token).await.status(), StatusCode::OK);
}

// @lat: [[users#People who left#Users who cannot be checked keep access]]
#[tokio::test]
async fn users_who_cannot_be_checked_keep_access() {
    let gw = gateway().await;
    let console = console_token_of(&console_sign_in(&gw).await);
    // The IdP wants the person at the keyboard, which is not proof they left.
    gw.idp.lock().unwrap().disabled = true;
    gw.idp.lock().unwrap().refusal = Some("interaction_required");
    assert_eq!(check_ana(&gw).await, Some(Outcome::Unchecked));
    // There is no token to ask with.
    idp_sessions(&gw).remove("ana.silva");
    assert_eq!(check_ana(&gw).await, Some(Outcome::Unchecked));
    assert!(accepted(&gw, &console).await);
    assert!(!ana(&gw).is_disabled());
}

// @lat: [[users#People who left#The last admin is kept]]
#[tokio::test]
async fn the_last_admin_is_kept_until_there_is_another() {
    let gw = gateway().await;
    gw.idp.lock().unwrap().realm_roles = vec!["admin".into()];
    let console = console_token_of(&console_sign_in(&gw).await);
    gw.state.disable_user("admin", "ana.silva").await.unwrap();
    gw.idp.lock().unwrap().disabled = true;
    for _ in 0..2 {
        assert_eq!(check_ana(&gw).await, Some(Outcome::Kept));
    }
    assert!(accepted(&gw, &console).await);

    gw.state.enable_user("admin", "ana.silva").await.unwrap();
    assert_eq!(check_ana(&gw).await, Some(Outcome::Ended));
    assert!(!accepted(&gw, &console).await);
}

// @lat: [[users#People who left#Only an admin ends an admin's disable]]
#[tokio::test]
async fn signing_in_does_not_end_an_admins_disable() {
    let gw = gateway().await;
    let app = token_router(&gw);
    let admin = local_admin_token(&gw);
    console_sign_in(&gw).await;
    gw.idp.lock().unwrap().disabled = true;
    assert_eq!(check_ana(&gw).await, Some(Outcome::Ended));
    let since = ana(&gw).disabled.unwrap().at;
    next_second().await;
    // An admin disables them as well: now it is the admin's to end.
    let (status, _) = admin_post(&app, "/admin/users/ana.silva/disable", &admin).await;
    assert_eq!(status, StatusCode::OK);
    let disabled = ana(&gw).disabled.unwrap();
    assert_eq!(disabled.reason, DisableReason::Admin);
    assert_eq!(disabled.by.as_deref(), Some("admin"));
    assert_eq!(disabled.at, since);
    gw.idp.lock().unwrap().disabled = false;
    let back = location(&console_sign_in(&gw).await);
    assert!(!back.starts_with("/#amoeba_token="), "{back}");
    assert!(ana(&gw).is_disabled());

    let (status, _) = admin_post(&app, "/admin/users/ana.silva/enable", &admin).await;
    assert_eq!(status, StatusCode::OK);
    next_second().await;
    let fresh = console_token_of(&console_sign_in(&gw).await);
    assert_eq!(me_status(&app, &fresh).await, StatusCode::OK);

    // An admin's disable that could not be saved is in memory only. The
    // check does not turn it into one that signing in ends.
    gw.state.cut_off_user("ana.silva", true, now());
    gw.idp.lock().unwrap().disabled = true;
    check_ana(&gw).await;
    assert!(!ana(&gw).may_return_by_sign_in());
    gw.idp.lock().unwrap().disabled = false;
    let fresh = console_token_of(&console_sign_in(&gw).await);
    assert_eq!(me_status(&app, &fresh).await, StatusCode::UNAUTHORIZED);
}

// @lat: [[users#People who left#An assertion brings no one back]]
#[tokio::test]
async fn an_id_jag_assertion_does_not_bring_a_leaver_back() {
    let gw = gateway().await;
    console_sign_in(&gw).await;
    gw.idp.lock().unwrap().disabled = true;
    assert_eq!(check_ana(&gw).await, Some(Outcome::Ended));
    let res = redeem(&gw, &id_jag(&gw, "a-1", CLIENT_ID, "oauth-id-jag+jwt")).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(res).await["error"], "invalid_grant");
    assert!(ana(&gw).is_disabled());
}

// @lat: [[users#People who left#A sign-in during a check wins]]
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sign_in_during_a_check_wins() {
    let gw = gateway().await;
    let app = token_router(&gw);
    let console = console_token_of(&console_sign_in(&gw).await);
    let refused = idp_sessions(&gw).get("ana.silva").unwrap();
    // The refusal of a session replaced since then changes nothing.
    idp_sessions(&gw).set("ana.silva", "kc", "newer-rt");
    let change = gw.state.disable_leaver("ana.silva", &refused).await;
    assert_eq!(change.unwrap(), LeaverChange::SignedInAgain);
    assert!(accepted(&gw, &console).await);

    // Now the new session comes while the disable, already saved, is still
    // revoking: that blocks on this FIFO until it is read.
    personal_token(&app, &console).await;
    let refused = idp_sessions(&gw).get("ana.silva").unwrap();
    let fifo = gw._dir.path().join("issued_tokens.tmp");
    let made = std::process::Command::new("mkfifo").arg(&fifo).status();
    assert!(made.unwrap().success());
    let state = gw.state.clone();
    let disable = tokio::spawn(async move { state.disable_leaver("ana.silva", &refused).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while !ana(&gw).is_disabled() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the disable saved");
    idp_sessions(&gw).set("ana.silva", "kc", "newest-rt");
    let release = tokio::task::spawn_blocking(move || std::fs::read_to_string(fifo));
    release.await.unwrap().unwrap();
    assert_eq!(disable.await.unwrap().unwrap(), LeaverChange::Ended);
    let session = idp_sessions(&gw).get("ana.silva").unwrap();
    assert_eq!(session.refresh_token, "newest-rt");
    // The rest of that sign-in.
    gw.state.restore_returned("ana.silva").await.unwrap();
    assert!(!ana(&gw).is_disabled());
    assert_eq!(idp_sessions(&gw).get("ana.silva"), Some(session));
}

/// Whichever comes first, whoever gets to sign in has a token that works.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disable_racing_a_sign_in_never_leaves_a_dead_token() {
    let gw = gateway().await;
    for delay in [0, 0, 0, 1, 1, 1, 2, 4] {
        console_sign_in(&gw).await;
        let refused = idp_sessions(&gw).get("ana.silva").unwrap();
        let disable = async {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            gw.state.disable_leaver("ana.silva", &refused).await
        };
        let (change, signed_in) = tokio::join!(disable, console_sign_in(&gw));
        let change = change.unwrap();
        let fresh = console_token_of(&signed_in);
        assert!(accepted(&gw, &fresh).await, "{delay} ms: {change:?}");
        assert!(!ana(&gw).is_disabled(), "{delay} ms: {change:?}");
        let session = idp_sessions(&gw).get("ana.silva");
        assert!(
            session.is_some_and(|s| s != refused),
            "{delay} ms: {change:?}"
        );
    }
}

// @lat: [[users#People who left#A disable that cannot be saved is repeated]]
#[cfg(unix)]
#[tokio::test]
async fn a_leaver_who_cannot_be_saved_is_tried_again() {
    let gw = gateway().await;
    let console = console_token_of(&console_sign_in(&gw).await);
    let refused = idp_sessions(&gw).get("ana.silva").unwrap();
    gw.idp.lock().unwrap().disabled = true;
    let fault = SaveFault::inject(&users_file(&gw));
    let outcome = leaver::end_access(&gw.state, "ana.silva", "refused", &refused).await;
    assert_eq!(outcome, Outcome::Kept);
    fault.recover();
    assert!(accepted(&gw, &console).await);
    assert!(!ana(&gw).is_disabled());

    assert_eq!(check_ana(&gw).await, Some(Outcome::Ended));
    assert!(!accepted(&gw, &console).await);
}

// @lat: [[users#People who left#The check repeats until turned off]]
#[tokio::test]
async fn the_check_repeats_and_zero_turns_it_off() {
    let gw = gateway().await;
    let console = console_token_of(&console_sign_in(&gw).await);
    leaver::spawn(gw.state.clone(), Duration::ZERO);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(gw.idp.lock().unwrap().refreshes, 0);

    leaver::spawn(gw.state.clone(), Duration::from_millis(50));
    let wait = Duration::from_secs(20);
    tokio::time::timeout(wait, async {
        while gw.idp.lock().unwrap().refreshes < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("asks again and again");
    assert!(accepted(&gw, &console).await);
    gw.idp.lock().unwrap().disabled = true;
    tokio::time::timeout(wait, async {
        while accepted(&gw, &console).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("access ends without anyone doing anything");
}

#[tokio::test]
async fn a_disable_lists_the_jti_of_every_revoked_token_for_the_log_only() {
    let gw = gateway().await;
    let app = token_router(&gw);
    let console = console_token_of(&console_sign_in(&gw).await);
    let personal = personal_token(&app, &console).await;
    let (access, _) = connect_with_idp(&gw).await;
    let mut jtis = Vec::new();
    for token in [&personal, &access] {
        let claims = gw.state.jwt_engine.verify_token(token).await.unwrap();
        jtis.push(claims.jti);
    }
    let mut change = gw.state.disable_user("ana.silva", "admin").await.unwrap();
    jtis.sort();
    change.revoked.sort();
    assert_eq!(change.revoked, jtis);
    let answer = serde_json::to_value(&change).unwrap();
    assert!(answer.get("revoked").is_none(), "{answer}");
}

// @lat: [[users#Disabling a user#The users file is never readable by others]]
#[cfg(unix)]
#[test]
fn a_save_never_shows_the_password_hashes_to_others() {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("users.json").to_str().unwrap().to_string();
    let mut store = UserStore::default();
    let roles = vec!["analyst".to_string()];
    store
        .add_user("ana", "a-long-password", roles, "org_hq".into())
        .unwrap();
    let ana = store.users["ana"].clone();
    for i in 0..200 {
        store.users.insert(format!("user{i}"), ana.clone());
    }
    let tmp = format!("{path}.{}.tmp", std::process::id());
    let mode = |p: &str| std::fs::metadata(p).map(|m| m.permissions().mode() & 0o777);

    // Left by a save that was killed, and open in someone else's hands.
    std::fs::write(&tmp, "").unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut held = std::fs::File::open(&tmp).unwrap();
    store.save(&path).unwrap();
    let mut seen = String::new();
    held.read_to_string(&mut seen).unwrap();
    assert!(!seen.contains("$argon2"), "written into a file others hold");

    // Nor is there a moment in a save when others could open it.
    let done = AtomicBool::new(false);
    let shown = std::thread::scope(|scope| {
        let watch = scope.spawn(|| {
            let mut shown = 0;
            while !done.load(Ordering::Relaxed) {
                shown += usize::from(mode(&tmp).is_ok_and(|m| m & 0o077 != 0));
            }
            shown
        });
        for _ in 0..500 {
            store.save(&path).unwrap();
        }
        done.store(true, Ordering::Relaxed);
        watch.join().unwrap()
    });
    assert_eq!(shown, 0, "times the new file was open to others");
    assert_eq!(mode(&path).unwrap(), 0o600);
}

// @lat: [[users#People who left#An admin's unsaved disable is kept too]]
#[cfg(unix)]
#[tokio::test]
async fn signing_in_does_not_end_an_admins_disable_that_was_not_saved() {
    let gw = gateway().await;
    let app = token_router(&gw);
    let admin = local_admin_token(&gw);
    console_sign_in(&gw).await;
    gw.idp.lock().unwrap().disabled = true;
    assert_eq!(check_ana(&gw).await, Some(Outcome::Ended));

    // On record it stays the check's, which signing in may end.
    let uri = "/admin/users/ana.silva/disable";
    let fault = SaveFault::inject(&users_file(&gw));
    let (status, body) = admin_post(&app, uri, &admin).await;
    fault.recover();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["saved"], false);
    assert!(ana(&gw).may_return_by_sign_in());
    gw.idp.lock().unwrap().disabled = false;
    let back = location(&console_sign_in(&gw).await);
    let signed_in = back.starts_with("/#amoeba_token=");
    assert!(!signed_in, "signing in ended the admin's disable");
    assert!(ana(&gw).is_disabled());

    // The retry the answer asks for saves it, and an admin can end it.
    let (status, _) = admin_post(&app, uri, &admin).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ana(&gw).disabled.unwrap().reason, DisableReason::Admin);
    let (status, _) = admin_post(&app, "/admin/users/ana.silva/enable", &admin).await;
    assert_eq!(status, StatusCode::OK);
    let fresh = console_token_of(&console_sign_in(&gw).await);
    assert_eq!(me_status(&app, &fresh).await, StatusCode::OK);

    // From then on the check's own disable ends by signing in, as before.
    gw.idp.lock().unwrap().disabled = true;
    assert_eq!(check_ana(&gw).await, Some(Outcome::Ended));
    gw.idp.lock().unwrap().disabled = false;
    let fresh = console_token_of(&console_sign_in(&gw).await);
    assert_eq!(me_status(&app, &fresh).await, StatusCode::OK);
}

/// A gateway where Ana signs in with `kc`, and `people` others with another
/// provider, `other`, at `issuer`.
fn with_another_idp(gw: &Gateway, issuer: &str, people: usize) -> Arc<AppState> {
    let mut store = UserStore::load(&users_file(gw)).unwrap();
    for i in 0..people {
        let mut user = store.users["ana.silva"].clone();
        user.idp = Some(IdpLink {
            provider: "other".into(),
            subject: format!("other-{i}"),
        });
        store.users.insert(format!("person{i}"), user);
    }
    store.save(&users_file(gw)).unwrap();
    let kc = gw.state.providers.get().unwrap().get("kc").unwrap();
    let settings = [("kc", kc.client.issuer.as_str()), ("other", issuer)].map(|(id, issuer)| {
        serde_json::from_value::<ProviderSettings>(json!({
            "id": id, "preset": "keycloak", "issuer": issuer,
            "client_id": IDP_CLIENT, "client_secret": "idp-secret",
        }))
        .unwrap()
    });
    let providers = Providers::new(&settings, ORIGIN, Some(gw._dir.path()))
        .unwrap()
        .with_active_cache(Duration::ZERO);
    for i in 0..people {
        providers.sessions.set(&format!("person{i}"), "other", "rt");
    }
    let state = restarted(gw);
    let _ = state.providers.set(Arc::new(providers));
    state
}

/// Another identity provider: how it answers for its metadata and tokens.
async fn serve_idp(
    metadata: axum::routing::MethodRouter,
    token: axum::routing::MethodRouter,
) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/.well-known/openid-configuration", metadata)
        .route("/token", token);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    issuer
}

/// Metadata for the issuer asked, by its `Host`.
fn metadata() -> axum::routing::MethodRouter {
    get(|headers: axum::http::HeaderMap| async move {
        let issuer = format!("http://{}", headers["host"].to_str().unwrap());
        Json(json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/authorize"),
            "token_endpoint": format!("{issuer}/token"),
            "jwks_uri": format!("{issuer}/jwks"),
        }))
    })
}

// @lat: [[users#People who left#A silent provider delays no other]]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_provider_does_not_delay_the_check_of_another() {
    let silent = || async { std::future::pending::<StatusCode>().await };
    let never_answers = serve_idp(get(silent), axum::routing::post(silent)).await;
    let stopped_answering = serve_idp(metadata(), axum::routing::post(silent)).await;
    for issuer in [never_answers, stopped_answering] {
        let gw = gateway().await;
        let console = console_token_of(&console_sign_in(&gw).await);
        let state = with_another_idp(&gw, &issuer, 12);
        let before = gw.idp.lock().unwrap().refreshes;
        leaver::spawn(state.clone(), Duration::from_millis(50));
        // Coupled to the silent one, the check would wait out its HTTP timeout
        // (10 s) each time, so Ana would be asked a third time only after 20 s.
        // The margin is for another test in this binary: a role sync waits on
        // the process-wide users lock, which a lock test holds for up to
        // USERS_LOCK_TIMEOUT.
        let soon = amoeba::auth::users::USERS_LOCK_TIMEOUT + Duration::from_secs(5);
        tokio::time::timeout(soon, async {
            while gw.idp.lock().unwrap().refreshes < before + 3 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Ana is asked about again and again");
        gw.idp.lock().unwrap().disabled = true;
        tokio::time::timeout(soon, async {
            while state.jwt_engine.verify_token(&console).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Ana's access ends");
        let store = UserStore::load(&users_file(&gw)).unwrap();
        assert!(!store.users["person0"].is_disabled());
    }
}

/// Each failed read of an address may take ten seconds.
#[tokio::test]
async fn a_providers_metadata_is_asked_for_once_per_check() {
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = asked.clone();
    let broken = get(move || async move {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        StatusCode::INTERNAL_SERVER_ERROR
    });
    let issuer = serve_idp(broken, axum::routing::post(|| async { StatusCode::OK })).await;
    let gw = gateway().await;
    console_sign_in(&gw).await;
    let state = with_another_idp(&gw, &issuer, 12);
    for check in 1..=2 {
        let outcomes = leaver::sweep(&state).await.unwrap();
        assert_eq!(outcomes.len(), 13);
        assert_eq!(outcomes["ana.silva"], Outcome::Active);
        for i in 0..12 {
            let outcome = &outcomes[&format!("person{i}")];
            assert!(matches!(outcome, Outcome::Unavailable(_)), "{outcome:?}");
        }
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), check);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_provider_gets_at_most_four_requests_at_once() {
    // Now, and the most so far.
    let open = Arc::new(Mutex::new((0, 0)));
    let seen = open.clone();
    let token = axum::routing::post(move || async move {
        {
            let mut open = open.lock().unwrap();
            open.0 += 1;
            open.1 = open.1.max(open.0);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        open.lock().unwrap().0 -= 1;
        Json(json!({ "access_token": "at", "token_type": "Bearer" }))
    });
    let issuer = serve_idp(metadata(), token).await;
    let gw = gateway().await;
    console_sign_in(&gw).await;
    let outcomes = leaver::sweep(&with_another_idp(&gw, &issuer, 20)).await;
    assert!(outcomes.unwrap().values().all(|o| *o == Outcome::Active));
    assert_eq!(seen.lock().unwrap().1, 4);
}
