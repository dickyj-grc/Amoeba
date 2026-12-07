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
    /// The IdP is down: the token endpoint answers 503.
    down: bool,
    realm_roles: Vec<String>,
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
            Json(json!({
                "access_token": "idp-at", "token_type": "Bearer",
                "id_token": id_token(&idp, nonce.as_deref()),
                "refresh_token": "idp-rt-0",
            }))
            .into_response()
        }
        Some("refresh_token") if idp.disabled => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid_grant", "error_description": "Account disabled" })),
        )
            .into_response(),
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
    let res = send(
        &gw.app,
        post_form(
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", &q["code"]),
                ("redirect_uri", REDIRECT),
                ("client_id", CLIENT_ID),
                ("code_verifier", VERIFIER),
            ],
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let body = body_json(res).await;
    (
        body["access_token"].as_str().unwrap().to_string(),
        body["refresh_token"].as_str().unwrap().to_string(),
    )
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
    // Its last access token is revoked too.
    assert!(gw.state.jwt_engine.verify_token(&access).await.is_err());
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
