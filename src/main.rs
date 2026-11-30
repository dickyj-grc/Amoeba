use amoeba::auth::jwks::fetch_jwks;
use amoeba::auth::jwt::local_engine_with_revocation;
use amoeba::auth::middleware::{require_admin_role, unified_auth_middleware};
use amoeba::auth::revocation::RevocationStore;
use amoeba::auth::{AuthMode, JwtEngine};
use amoeba::bootstrap;
use amoeba::config::settings::{
    AUTH_MODE_JWKS, AUTH_MODE_LOCAL_JWT, AmoebaConfig, AuthSettings, DEFAULT_BIND_ADDR,
    DEFAULT_CONFIG_PATH, DEFAULT_REVOCATION_FILE, DEFAULT_SERVICES_FILE, DEFAULT_USERS_FILE,
    ServerSettings,
};
use amoeba::routing::admin::{create_user, delete_user, list_users, update_user};
use amoeba::routing::apps_admin::{
    approve_app_tools, build_app_image, build_status, cancel_build, get_app_status, get_app_tools,
    get_library_entry, install_app, install_from_library, issue_service_token, list_apps,
    list_library, list_service_tokens, revoke_service_token, uninstall_app, update_app_policy,
    update_app_settings,
};
use amoeba::routing::auth::{login, revoke};
use amoeba::routing::proxy::{proxy_handler, proxy_handler_root};
use amoeba::routing::{hub, oauth, resource_metadata};
use amoeba::state::AppState;
use axum::{
    Router, middleware,
    routing::{any, get, post},
};
use jsonwebtoken::{Algorithm, Validation};
use std::sync::Arc;
use tokio::sync::RwLock;
use tower_http::services::{ServeDir, ServeFile};
use tracing::{error, info, warn};

/// Algorithms accepted for tokens verified against a JWKS endpoint. The exact
/// algorithm is further restricted per key (see `JwtEngine::verify_token`).
const JWKS_ALGORITHMS: &[Algorithm] = &[
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];

#[tokio::main]
async fn main() {
    // Initialize JSON Tracing
    tracing_subscriber::fmt()
        .with_env_filter("info")
        .json()
        .init();

    let config = match load_settings() {
        Ok(config) => config,
        Err(e) => {
            error!("configuration error: {e}");
            std::process::exit(1);
        }
    };

    let revocation_store = RevocationStore::persistent(&config.auth.revocation_file);

    let mut validation = Validation::default();
    if let Some(issuer) = &config.auth.issuer {
        validation.set_issuer(&[issuer.clone()]);
    }
    if let Some(audience) = &config.auth.audience {
        validation.set_audience(&[audience.clone()]);
    }

    // Configure Authentication Mode
    let jwt_engine = match config.auth.mode.as_str() {
        AUTH_MODE_LOCAL_JWT => {
            let secret = match config.auth.resolve_jwt_secret() {
                Ok(secret) => secret,
                Err(e) => {
                    error!("configuration error: {e}");
                    std::process::exit(1);
                }
            };
            let mut engine = local_engine_with_revocation(secret, revocation_store.clone());
            engine.validation = validation;
            Arc::new(engine)
        }
        AUTH_MODE_JWKS => {
            let jwks_url = config
                .auth
                .jwks_url
                .clone()
                .expect("validated by AmoebaConfig::load");
            let jwks = match fetch_jwks(&jwks_url).await {
                Ok(jwks) => jwks,
                Err(e) => {
                    error!("configuration error: failed to load initial JWKS: {e}");
                    std::process::exit(1);
                }
            };
            info!(
                "🔑 Loaded {} JWKS public key(s) from {jwks_url}",
                jwks.keys.len()
            );

            let cached_keys = Arc::new(RwLock::new(jwks));
            amoeba::auth::jwks::start_jwks_refresh_daemon(jwks_url.clone(), cached_keys.clone());

            let mut validation = validation;
            validation.algorithms = JWKS_ALGORITHMS.to_vec();
            Arc::new(JwtEngine {
                mode: AuthMode::Jwks {
                    jwks_url,
                    cached_keys,
                },
                validation,
                revocation_store: Some(revocation_store.clone()),
            })
        }
        _ => unreachable!("AmoebaConfig::load rejects unknown auth modes"),
    };

    // Initialize App State & Dynamic File Watchers. AMOEBA_SERVICES_FILE lets a
    // native (non-container) run keep its catalog outside /etc/amoeba.
    let services_file =
        std::env::var("AMOEBA_SERVICES_FILE").unwrap_or_else(|_| DEFAULT_SERVICES_FILE.to_string());
    if bootstrap::enabled() {
        first_run(&config, &services_file);
    }
    let app_state = AppState::new(
        &services_file,
        &config.auth.users_file,
        jwt_engine,
        Some(revocation_store),
    );

    // Admin-only user management routes: require both a valid JWT and the "admin"
    // role. route_layer calls stack innermost-first, so unified_auth_middleware
    // (added last) runs before require_admin_role, matching the order Claims must
    // be attached before the role check can read them.
    let admin_routes = Router::new()
        .route("/users", post(create_user).get(list_users))
        .route(
            "/users/:username",
            axum::routing::patch(update_user).delete(delete_user),
        )
        .route("/apps", post(install_app).get(list_apps))
        .route("/library", axum::routing::get(list_library))
        .route("/library/:id", axum::routing::get(get_library_entry))
        .route("/library/:id/install", post(install_from_library))
        .route(
            "/apps/:name",
            axum::routing::get(get_app_status)
                .patch(update_app_policy)
                .delete(uninstall_app),
        )
        .route(
            "/apps/:name/settings",
            axum::routing::patch(update_app_settings),
        )
        .route("/apps/:name/tools", get(get_app_tools))
        .route("/apps/:name/tools/approve", post(approve_app_tools))
        .route(
            "/apps/:name/build",
            post(build_app_image).get(build_status).delete(cancel_build),
        )
        .route("/apps/:name/token", post(issue_service_token))
        .route(
            "/apps/:name/tokens",
            axum::routing::get(list_service_tokens),
        )
        .route(
            "/apps/:name/tokens/:jti",
            axum::routing::delete(revoke_service_token),
        )
        .route("/oauth/connections", get(oauth::list_connections))
        .route(
            "/oauth/connections/:id",
            axum::routing::delete(oauth::revoke_connection),
        )
        .route_layer(middleware::from_fn(require_admin_role))
        .route_layer(middleware::from_fn_with_state(
            app_state.clone(),
            unified_auth_middleware,
        ));

    // Auth routes: login is public; revoke requires a valid JWT (admin role checked
    // inside the handler after the middleware attaches Claims).
    let revoke_route =
        Router::new()
            .route("/revoke", post(revoke))
            .route_layer(middleware::from_fn_with_state(
                app_state.clone(),
                unified_auth_middleware,
            ));

    let auth_routes = Router::new()
        .route("/login", post(login))
        .merge(revoke_route);

    // Proxy routes handle their own auth inside proxy_handler, since whether a
    // token is required at all depends on the target service's "public" flag,
    // which isn't known until the service catalog has been consulted.
    // MCP clients find who issues tokens for a service here (RFC 9728).
    let mut servers: Vec<String> = if config.auth.authorization_servers.is_empty() {
        config.auth.issuer.iter().cloned().collect()
    } else {
        config.auth.authorization_servers.clone()
    };

    // Amoeba's own authorization server, so ChatGPT or Claude can sign a
    // person in with one URL.
    if config.oauth.enabled {
        let secret = config
            .auth
            .resolve_jwt_secret()
            .expect("checked when the engine was built");
        match amoeba::oauth::OAuthServer::new(&config.oauth, &secret, Some(app_state.config_dir()))
        {
            Ok(server) => {
                info!("🔐 OAuth authorization server on at {}", server.issuer());
                if !servers.iter().any(|s| s == server.issuer()) {
                    servers.insert(0, server.issuer().to_string());
                }
                let _ = app_state.oauth.set(Arc::new(server));
            }
            Err(e) => {
                error!("configuration error: {e}");
                std::process::exit(1);
            }
        }
    }
    let _ = app_state.authorization_servers.set(servers);

    let oauth_routes = Router::new()
        .route(
            "/authorize",
            get(oauth::authorize).post(oauth::authorize_submit),
        )
        .route("/token", post(oauth::token))
        .route("/register", post(oauth::register));

    let app = Router::new()
        .route(
            "/.well-known/oauth-protected-resource/v1/:service_name",
            get(resource_metadata::metadata_root),
        )
        .route(
            "/.well-known/oauth-protected-resource/v1/:service_name/*subpath",
            get(resource_metadata::metadata),
        )
        .route(oauth::METADATA_PATH, get(oauth::metadata))
        // The zero-idle tool hub: search every app's tools, wake one to call.
        .route(hub::HUB_PATH, post(hub::handle).get(hub::get_not_allowed))
        .route(
            "/.well-known/oauth-protected-resource/mcp/hub",
            get(hub::metadata),
        )
        .nest("/oauth", oauth_routes)
        .route("/v1/:service_name/", any(proxy_handler_root))
        .route("/v1/:service_name/*subpath", any(proxy_handler))
        .nest("/admin", admin_routes)
        .nest("/auth", auth_routes)
        .with_state(app_state);

    // The web console, when the image ships it, at every path the API doesn't use.
    let console_dir =
        std::env::var("AMOEBA_CONSOLE_DIR").unwrap_or_else(|_| "/app/console".to_string());
    let index = std::path::Path::new(&console_dir).join("index.html");
    let app = if index.is_file() {
        info!("serving the web console from {console_dir}");
        app.fallback_service(ServeDir::new(&console_dir).fallback(ServeFile::new(index)))
    } else {
        app
    };

    let bind_addr = config.server.bind_addr;
    let listener = tokio::net::TcpListener::bind(&bind_addr).await.unwrap();
    info!("🚀 Amoeba Compute Orchestrator running on http://{bind_addr}");
    // The client's address feeds the sign-in and request rate limits.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
    .unwrap();
}

/// Sets up what the quick start needs on first run: an admin user and an
/// empty catalog. Exits when it cannot, since the server would be unusable.
fn first_run(config: &AmoebaConfig, services_file: &str) {
    if config.auth.mode == AUTH_MODE_LOCAL_JWT {
        let users_file = &config.auth.users_file;
        let dir = std::path::Path::new(users_file)
            .parent()
            .unwrap_or(std::path::Path::new("."));
        match bootstrap::ensure_admin(users_file, dir) {
            Ok(Some(password)) => warn!(
                "first run: created user 'admin' with password {password} (also in {}); sign in and change it",
                dir.join(bootstrap::ADMIN_PASSWORD_FILE).display()
            ),
            Ok(None) => {}
            Err(e) => {
                error!("first run: could not create the admin user: {e}");
                std::process::exit(1);
            }
        }
    }
    match bootstrap::ensure_catalog(services_file) {
        Ok(true) => info!("first run: created an empty service catalog at {services_file}"),
        Ok(false) => {}
        Err(e) => {
            error!("first run: {e}");
            std::process::exit(1);
        }
    }
}

/// Loads `config.toml` (path from `AMOEBA_CONFIG`, default
/// `/etc/amoeba/config.toml`). When the file doesn't exist, falls back to
/// legacy environment-based configuration: local JWT mode, the secret from
/// `AMOEBA_LOCAL_JWT_SECRET`, fixed state paths, `0.0.0.0:8080`. That fallback
/// still fails closed — a missing signing secret is a startup error, never a
/// silent default.
fn load_settings() -> Result<AmoebaConfig, String> {
    let config_path =
        std::env::var("AMOEBA_CONFIG").unwrap_or_else(|_| DEFAULT_CONFIG_PATH.to_string());

    if std::path::Path::new(&config_path).is_file() {
        return AmoebaConfig::load(&config_path);
    }

    warn!(
        "{config_path} not found; falling back to environment-based defaults (local_jwt mode, fixed paths)"
    );
    let jwt_secret = match std::env::var("AMOEBA_LOCAL_JWT_SECRET") {
        Ok(secret) => secret,
        // The quick start opts in to a generated secret kept with the state.
        Err(_) if bootstrap::enabled() => {
            let dir = std::path::Path::new(DEFAULT_USERS_FILE)
                .parent()
                .expect("an absolute path");
            bootstrap::jwt_secret(dir)?
        }
        Err(_) => {
            return Err(
                "AMOEBA_LOCAL_JWT_SECRET is not set and no config file was found; \
                 refusing to start with an insecure default secret"
                    .to_string(),
            );
        }
    };

    Ok(AmoebaConfig {
        server: ServerSettings {
            bind_addr: DEFAULT_BIND_ADDR.to_string(),
            mode: None,
        },
        auth: AuthSettings {
            mode: AUTH_MODE_LOCAL_JWT.to_string(),
            issuer: None,
            audience: None,
            jwks_url: None,
            jwt_secret: Some(jwt_secret),
            users_file: DEFAULT_USERS_FILE.to_string(),
            revocation_file: DEFAULT_REVOCATION_FILE.to_string(),
            authorization_servers: Vec::new(),
        },
        // AMOEBA_OAUTH_PUBLIC_URL turns on the OAuth server without a config file.
        oauth: match std::env::var("AMOEBA_OAUTH_PUBLIC_URL") {
            Ok(url) if !url.trim().is_empty() => {
                let oauth = amoeba::config::settings::OAuthSettings {
                    enabled: true,
                    public_url: Some(url),
                    ..Default::default()
                };
                oauth.validated_public_url()?;
                oauth
            }
            _ => Default::default(),
        },
    })
}
