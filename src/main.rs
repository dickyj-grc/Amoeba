use amoeba::auth::jwks::fetch_jwks;
use amoeba::auth::jwt::local_engine_with_revocation;
use amoeba::auth::middleware::{
    require_admin_role, require_deploy_access, unified_auth_middleware,
};
use amoeba::auth::revocation::RevocationStore;
use amoeba::auth::{AuthMode, JwtEngine};
use amoeba::bootstrap;
use amoeba::config::settings::{
    AUTH_MODE_JWKS, AUTH_MODE_LOCAL_JWT, AmoebaConfig, AuthSettings, DEFAULT_BIND_ADDR,
    DEFAULT_CONFIG_PATH, DEFAULT_REVOCATION_FILE, DEFAULT_SERVICES_FILE, DEFAULT_USERS_FILE,
    ServerSettings, TlsSettings,
};
use amoeba::routing::admin::{
    create_user, delete_user, disable_user, enable_user, list_users, server_info, update_user,
};
use amoeba::routing::apps_admin::{
    app_file_history, approve_app_tools, build_app_image, build_status, cancel_build,
    delete_app_file, get_app_file, get_app_status, get_app_tools, get_library_entry, install_app,
    install_by_name, install_from_library, issue_service_token, list_app_files, list_apps,
    list_library, list_service_tokens, preview_by_name, put_app_file, revoke_service_token,
    uninstall_app, update_app_policy, update_app_settings,
};
use amoeba::routing::auth::{issue_mcp_token, list_mcp_tokens, login, revoke, revoke_mcp_token};
use amoeba::routing::installed_mcp::{mcp_delete, mcp_get, mcp_handler};
use amoeba::routing::lockdown as lockdown_routes;
use amoeba::routing::proxy::{proxy_handler, proxy_handler_root};
use amoeba::routing::{health, hub, oauth, resource_metadata, sign_in};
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

fn main() {
    match std::env::args().nth(1).as_deref() {
        None => {}
        Some("--version") => {
            println!("amoeba {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some("--check-config") => std::process::exit(check_config()),
        Some(other) => {
            eprintln!("unknown argument {other}\nusage: amoeba [--check-config | --version]");
            std::process::exit(2);
        }
    }

    // Initialize JSON Tracing
    tracing_subscriber::fmt()
        .with_env_filter("info")
        .json()
        .init();

    keep_docker_calls_from_apps();
    serve();
}

/// Before anything asks Docker, and while this is the only thread.
fn keep_docker_calls_from_apps() {
    let path = services_file();
    // On a first run there is no catalog yet, and so no app.
    let catalog = match std::path::Path::new(&path).exists() {
        true => amoeba::config::watcher::load_catalog(&path)
            .map(Some)
            .map_err(|e| e.to_string()),
        false => Ok(None),
    };
    let docker_host = std::env::var("DOCKER_HOST").unwrap_or_default();
    let start = amoeba::lifecycle::names::check_start(catalog, &docker_host);
    for warning in start.warnings {
        warn!("{warning}");
    }
    if let Some((docker_host, why)) = start.refused {
        error!("{why}");
        // SAFETY: no other thread runs yet that could read the environment.
        unsafe { std::env::set_var("DOCKER_HOST", docker_host) };
    }
}

/// AMOEBA_SERVICES_FILE lets a native (non-container) run keep its catalog
/// outside /etc/amoeba.
fn services_file() -> String {
    std::env::var("AMOEBA_SERVICES_FILE").unwrap_or_else(|_| DEFAULT_SERVICES_FILE.to_string())
}

#[tokio::main]
async fn serve() {
    let config = match load_settings(false) {
        Ok(config) => config,
        Err(e) => {
            error!("configuration error: {e}");
            std::process::exit(1);
        }
    };

    let revocation_store = RevocationStore::persistent(&config.auth.revocation_file);

    // A lockdown changes the signing secret, and one that cannot be read must
    // not open the gateway.
    let state_dir = amoeba::state::config_dir_of(&services_file());
    let lockdown = match amoeba::lockdown::Record::load(&state_dir) {
        Ok(record) => record,
        Err(e) => {
            error!("cannot tell whether the gateway is locked down: {e}");
            std::process::exit(1);
        }
    };

    let mut validation = Validation::default();
    if let Some(issuer) = &config.auth.issuer {
        validation.set_issuer(std::slice::from_ref(issuer));
    }
    if let Some(audience) = &config.auth.audience {
        validation.set_audience(std::slice::from_ref(audience));
    }

    // Configure Authentication Mode
    let jwt_engine = match config.auth.mode.as_str() {
        AUTH_MODE_LOCAL_JWT => {
            let secret = match config.auth.signing_secret() {
                Ok(secret) => lockdown.signing_secret(secret),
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
            let issuer = config
                .auth
                .issuer
                .clone()
                .expect("validated by AmoebaConfig::load");
            // Without jwks_url, the issuer's discovery document names it.
            let jwks_url = match config.auth.jwks_url.clone().filter(|u| !u.is_empty()) {
                Some(url) => url,
                None => {
                    let http = amoeba::auth::oidc::http_client();
                    match amoeba::auth::oidc::discover(&http, &issuer).await {
                        Ok(doc) => doc.jwks_uri,
                        Err(e) => {
                            error!("configuration error: auth.jwks_url is not set and {e}");
                            std::process::exit(1);
                        }
                    }
                }
            };
            let jwks = match fetch_jwks(&jwks_url).await {
                Ok(jwks) => jwks,
                Err(e) => {
                    error!("configuration error: failed to load initial JWKS: {e}");
                    std::process::exit(1);
                }
            };
            info!(
                "🔑 Loaded {} JWKS public key(s) from {jwks_url} (claims: {:?} preset)",
                jwks.keys.len(),
                config.auth.preset
            );

            let cached_keys = Arc::new(RwLock::new(jwks));
            amoeba::auth::jwks::start_jwks_refresh_daemon(jwks_url.clone(), cached_keys.clone());

            let mut validation = validation;
            validation.algorithms = JWKS_ALGORITHMS.to_vec();
            validation.set_required_spec_claims(&["exp", "iss", "aud"]);
            let mapping = amoeba::auth::claims_map::ClaimMapping::new(
                config.auth.preset,
                &config.auth.claims,
                config.auth.audience.as_deref(),
            );
            Arc::new(JwtEngine {
                mode: AuthMode::Jwks {
                    jwks_url,
                    cached_keys,
                    mapping: Arc::new(mapping),
                },
                validation,
                revocation_store: Some(revocation_store.clone()),
            })
        }
        _ => unreachable!("AmoebaConfig::load rejects unknown auth modes"),
    };

    // Initialize App State & Dynamic File Watchers.
    let services_file = services_file();
    if bootstrap::enabled() {
        first_run(&config, &services_file);
    }
    // Before anything reads a saved key.
    match amoeba::sealed::start(&amoeba::state::config_dir_of(&services_file)) {
        Ok(None) => warn!(
            "saved keys are not encrypted: {} is not set (see docs/install.md)",
            amoeba::sealed::KEY_FILE_ENV
        ),
        Ok(Some(0)) => {}
        Ok(Some(changed)) => info!("🔐 encrypted {changed} saved key file(s)"),
        Err(e) => {
            error!("cannot use the encryption key: {e}");
            std::process::exit(1);
        }
    }
    let app_state = AppState::new(
        &services_file,
        &config.auth.users_file,
        jwt_engine,
        Some(revocation_store),
    );
    app_state.spawn_users_file_follower();
    // The work ledger, only when `[ledger]` is configured.
    if let Some(settings) = config.ledger.clone() {
        match amoeba::ledger::Ledger::open(settings) {
            Ok(ledger) => {
                info!("work ledger on (hub tools/call only)");
                let _ = app_state.ledger.set(ledger);
            }
            Err(e) => {
                error!("{e}");
                std::process::exit(1);
            }
        }
    }

    // Prometheus metrics, only when `[metrics]` is configured.
    if config.metrics.is_some() {
        let _ = app_state
            .metrics
            .set(Arc::new(amoeba::metering::metrics::Metrics::new()));
    }

    // The admin API has two gates. Deploy routes (install, build, settings,
    // status, uninstall, a service token for the app, its files) also accept a
    // `deployer` token, for apps that token's user deployed; everything
    // else needs `admin`. route_layer calls stack innermost-first, so
    // unified_auth_middleware (added last) attaches Claims before the gate.
    let deploy_routes = Router::new()
        .route("/apps", post(install_app).get(list_apps))
        .route("/library", axum::routing::get(list_library))
        .route("/library/:id", axum::routing::get(get_library_entry))
        .route("/library/:id/install", post(install_from_library))
        // Install any MCP server by registry, npm or PyPI name; it runs in
        // the sandbox like a library app.
        .route("/by-name/preview", post(preview_by_name))
        .route("/by-name/install", post(install_by_name))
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
        .route(
            "/apps/:name/build",
            post(build_app_image).get(build_status).delete(cancel_build),
        )
        .route("/apps/:name/token", post(issue_service_token))
        // A deployer may change its own app's files (scripts, queries,
        // prompts) without reinstalling; each change is audited with hashes.
        .route("/apps/:name/files", get(list_app_files))
        .route(
            "/apps/:name/files/:folder/*path",
            get(get_app_file)
                .put(put_app_file)
                .delete(delete_app_file)
                // A folder may hold up to 64 MiB, so one file may too.
                .layer(axum::extract::DefaultBodyLimit::max(
                    amoeba::apps::files::MAX_BYTES_LIMIT as usize,
                )),
        )
        .route("/apps/:name/file-history", get(app_file_history))
        .route_layer(middleware::from_fn_with_state(
            app_state.clone(),
            require_deploy_access,
        ))
        .route_layer(middleware::from_fn_with_state(
            app_state.clone(),
            unified_auth_middleware,
        ));
    let admin_routes = Router::new()
        .route(
            "/services/catalog/odoo",
            get(amoeba::routing::apps_admin::odoo_catalog_template),
        )
        .route(
            "/services/catalog/preview",
            post(amoeba::routing::apps_admin::preview_catalog),
        )
        .route(
            "/services/external",
            post(amoeba::routing::apps_admin::register_external),
        )
        .route(
            "/services/:name/catalog",
            get(amoeba::routing::apps_admin::get_access_catalog)
                .patch(amoeba::routing::apps_admin::update_access_catalog_grants),
        )
        .route("/users", post(create_user).get(list_users))
        .route(
            "/users/:username",
            axum::routing::patch(update_user).delete(delete_user),
        )
        .route("/users/:username/disable", post(disable_user))
        .route("/users/:username/enable", post(enable_user))
        .route("/apps/:name/tools", get(get_app_tools))
        .route("/apps/:name/tools/approve", post(approve_app_tools))
        .route(
            "/apps/:name/tokens",
            axum::routing::get(list_service_tokens),
        )
        .route(
            "/apps/:name/tokens/:jti",
            axum::routing::delete(revoke_service_token),
        )
        .route("/server", get(server_info))
        .route("/flow", get(amoeba::routing::flow::flow_status))
        .route(
            "/flow/clear",
            post(amoeba::routing::flow::clear_flow_session),
        )
        .route(
            "/ledger/status",
            get(amoeba::routing::ledger_routes::admin_status),
        )
        .route(
            "/activity/requests",
            get(amoeba::routing::ledger_routes::activity_requests),
        )
        .route(
            "/activity/request",
            get(amoeba::routing::ledger_routes::activity_request),
        )
        .route(
            "/activity/lifecycle",
            get(amoeba::routing::ledger_routes::activity_lifecycle),
        )
        .route(
            "/activity/summary",
            get(amoeba::routing::ledger_routes::activity_summary),
        )
        .route("/keys", get(lockdown_routes::list_keys))
        .route(
            "/keys/:app/:key",
            axum::routing::put(lockdown_routes::renew_key),
        )
        .route(
            "/keys/:app/:key/revoked",
            post(lockdown_routes::mark_revoked),
        )
        .route("/lockdown", post(lockdown_routes::start_lockdown))
        .route("/oauth/connections", get(oauth::list_connections))
        .route(
            "/oauth/connections/:id",
            axum::routing::delete(oauth::revoke_connection),
        )
        .route_layer(middleware::from_fn(require_admin_role))
        .route_layer(middleware::from_fn_with_state(
            app_state.clone(),
            unified_auth_middleware,
        ))
        .merge(deploy_routes);

    // Auth routes: login is public; the rest need a valid token. Revoke
    // checks the admin role itself; personal tokens are for every user.
    let signed_in_routes = Router::new()
        .route("/revoke", post(revoke))
        .route("/mcp-token", post(issue_mcp_token))
        .route("/mcp-tokens", get(list_mcp_tokens))
        .route("/mcp-tokens/:jti", axum::routing::delete(revoke_mcp_token))
        .route("/me", get(sign_in::me))
        .route_layer(middleware::from_fn_with_state(
            app_state.clone(),
            unified_auth_middleware,
        ));

    let auth_routes = Router::new()
        .route("/login", post(login))
        .route("/providers", get(sign_in::list_providers))
        .route("/oidc/:id/start", get(sign_in::start))
        .route("/oidc/:id/callback", get(sign_in::callback))
        .merge(signed_in_routes);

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
            .signing_secret()
            .map(|s| lockdown.signing_secret(s))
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

    // "Sign in with ..." identity providers, also trusted for ID-JAG.
    if !config.auth.providers.is_empty() {
        let public_url = config.public_url().unwrap_or_default();
        match amoeba::auth::providers::Providers::new(
            &config.auth.providers,
            &public_url,
            Some(app_state.config_dir()),
        ) {
            Ok(providers) => {
                for p in &config.auth.providers {
                    info!(
                        "🔐 identity provider '{}' ({:?}): sign-in {}, ID-JAG clients {}",
                        p.id,
                        p.preset,
                        if p.sign_in_enabled() { "on" } else { "off" },
                        p.id_jag_clients.len()
                    );
                }
                let _ = app_state.providers.set(Arc::new(providers));
                amoeba::lifecycle::leaver::spawn(
                    app_state.clone(),
                    std::time::Duration::from_secs(
                        60 * u64::from(config.auth.leaver_check_minutes),
                    ),
                );
            }
            Err(e) => {
                error!("configuration error: {e}");
                std::process::exit(1);
            }
        }
    }

    let oauth_routes = Router::new()
        .route(
            "/authorize",
            get(oauth::authorize).post(oauth::authorize_submit),
        )
        .route("/token", post(oauth::token))
        .route("/register", post(oauth::register));

    let shutdown_state = app_state.clone();
    let app_state_for_metrics = app_state.clone();
    let ledger_auth_state = app_state.clone();
    let record_state = app_state.clone();
    let guard_state = app_state.clone();
    tokio::spawn({
        let state = app_state.clone();
        async move {
            if let Some(locked) = state.lockdown.locked() {
                warn!(
                    by = %locked.by,
                    "🔒 locked down: renew the saved keys in the console, then run `amoeba-admin unlock` on the server"
                );
                state.stop_all_apps().await;
            }
            state.lockdown.follow().await;
        }
    });
    // One MCP for every installed service. The handler checks the bearer
    // token itself, the same way the proxy does, because a service-scoped
    // token may list only the services it is allowed to call.
    let app = Router::new()
        // Unauthenticated probes, ahead of the console fallback.
        .route("/healthz", get(health::healthz))
        .route("/readyz", get(health::readyz))
        .route("/mcp", post(mcp_handler).get(mcp_get).delete(mcp_delete))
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
        .route(
            "/ledger",
            get(amoeba::routing::ledger_routes::read_work).route_layer(
                middleware::from_fn_with_state(ledger_auth_state, unified_auth_middleware),
            ),
        )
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
    // Before any route, the console's files and the proxy included.
    let app = app.layer(middleware::from_fn_with_state(
        guard_state,
        lockdown_routes::guard,
    ));
    // Outermost: every response, the console's included, gets an
    // `x-request-id`, and every API request one record (request_log).
    let app = app.layer(middleware::from_fn_with_state(
        record_state,
        amoeba::metering::request_log::request_record,
    ));

    let bind_addr = config.server.bind_addr;
    let listener = bind_or_exit(&bind_addr).await;
    info!("🚀 Amoeba Compute Orchestrator running on http://{bind_addr}");

    // Every listener stops accepting when this flips; see shutdown_signal.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let mut servers = tokio::task::JoinSet::new();

    if let Some(tls) = config.server.tls.clone() {
        amoeba::net::tls::install_crypto_provider();
        let https = bind_or_exit(&tls.https_bind_addr).await;
        info!(
            "🔒 HTTPS for {} on {} (certificates cached in {}{})",
            tls.domain,
            tls.https_bind_addr,
            tls.acme_cache_dir,
            if tls.staging {
                ", Let's Encrypt staging"
            } else {
                ""
            }
        );
        if !tls.http_redirect_bind_addr.is_empty() {
            let http = bind_or_exit(&tls.http_redirect_bind_addr).await;
            let redirect = amoeba::net::tls::redirect_router(tls.domain.clone());
            let mut stop = stop_rx.clone();
            servers.spawn(async move {
                let _ = axum::serve(http, redirect)
                    .with_graceful_shutdown(async move {
                        let _ = stop.wait_for(|s| *s).await;
                    })
                    .await;
            });
        }
        servers.spawn(amoeba::net::tls::serve(
            https,
            tls,
            app.clone(),
            stop_rx.clone(),
        ));
    }

    // `/metrics` on its own listener, never on the API's.
    if let Some(metrics) = config.metrics.clone() {
        let listener = bind_or_exit(&metrics.bind_addr).await;
        info!("📈 metrics on http://{}/metrics", metrics.bind_addr);
        amoeba::metering::metrics::spawn_upkeep(app_state_for_metrics.clone());
        let router = amoeba::metering::metrics::router(app_state_for_metrics, metrics.bearer_token);
        let mut stop = stop_rx.clone();
        servers.spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = stop.wait_for(|s| *s).await;
                })
                .await;
        });
    }

    // The client's address feeds the sign-in and request rate limits.
    let mut stop = stop_rx.clone();
    servers.spawn(async move {
        if let Err(e) = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = stop.wait_for(|s| *s).await;
        })
        .await
        {
            error!("http server failed: {e}");
        }
    });

    let locking_down = tokio::select! {
        () = shutdown_signal() => false,
        () = shutdown_state.lockdown.restart.notified() => true,
    };
    // Open requests may be the intruder's; the admin's answer needs a moment.
    let drain = if locking_down { 1 } else { drain_seconds() };
    info!("shutting down: no new connections; waiting up to {drain}s for open requests");
    let _ = stop_tx.send(true);
    let drained = tokio::time::timeout(std::time::Duration::from_secs(drain), async {
        while servers.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        warn!("requests still open after {drain}s (long streams); closing them");
        servers.abort_all();
    }
    // App containers stay up, so a restart does not cold-boot every app.
    shutdown_state.tasks.flush();
    // Drains queued ledger events and writes the clean-shutdown marker.
    if let Some(ledger) = shutdown_state.ledger.get().cloned() {
        let _ = tokio::task::spawn_blocking(move || ledger.shutdown()).await;
    }
    info!("stopped");
    if locking_down {
        // Not 0: a service manager that restarts on failure does too.
        std::process::exit(75);
    }
}

/// Binds `addr` or exits: a gateway that cannot listen is useless.
async fn bind_or_exit(addr: &str) -> tokio::net::TcpListener {
    match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(e) => {
            error!("cannot listen on {addr}: {e}");
            std::process::exit(1);
        }
    }
}

/// Seconds open requests get to finish on shutdown: `AMOEBA_DRAIN_SECONDS`,
/// default 25, under Compose's 30-second `stop_grace_period`.
fn drain_seconds() -> u64 {
    std::env::var("AMOEBA_DRAIN_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(25)
}

/// Resolves on SIGTERM (`docker stop`, Compose upgrades) or Ctrl-C.
// @lat: [[gateway#Gateway#Graceful shutdown]]
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(e) => {
                warn!("cannot listen for SIGTERM: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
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

/// `amoeba --check-config`: loads the config and the state it points at the
/// way a start would, prints the result and returns the exit code (0 when it
/// would start). Writes nothing and opens no ports.
fn check_config() -> i32 {
    let services_file = services_file();
    let result = load_settings(true)
        .and_then(|config| amoeba::ops::check_config::check_loaded(&config, &services_file));
    match result {
        Ok(lines) => {
            for line in lines {
                println!("ok  {line}");
            }
            println!("config ok for amoeba {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Err(e) => {
            eprintln!("config error for amoeba {}: {e}", env!("CARGO_PKG_VERSION"));
            1
        }
    }
}

/// Loads `config.toml` (path from `AMOEBA_CONFIG`, default
/// `/etc/amoeba/config.toml`). When the file doesn't exist, falls back to
/// legacy environment-based configuration: local JWT mode, the secret from
/// `AMOEBA_LOCAL_JWT_SECRET`, fixed state paths, `0.0.0.0:8080`. That fallback
/// still fails closed — a missing signing secret is a startup error, never a
/// silent default.
///
/// `check_only` reads the state without writing it: with bootstrap on and no
/// secret yet, a stand-in is used, since the first start would create one.
fn load_settings(check_only: bool) -> Result<AmoebaConfig, String> {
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
            if check_only {
                bootstrap::existing_jwt_secret(dir)?
                    .unwrap_or_else(|| "created by the gateway on its first start".to_string())
            } else {
                bootstrap::jwt_secret(dir)?
            }
        }
        Err(_) => {
            return Err(
                "AMOEBA_LOCAL_JWT_SECRET is not set and no config file was found; \
                 refusing to start with an insecure default secret"
                    .to_string(),
            );
        }
    };

    let mut config = AmoebaConfig {
        server: ServerSettings {
            bind_addr: DEFAULT_BIND_ADDR.to_string(),
            mode: None,
            // AMOEBA_DOMAIN serves HTTPS for that name with certificates from
            // Let's Encrypt, and turns on the OAuth server at it.
            tls: TlsSettings::from_env(|k| std::env::var(k).ok()),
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
            ..Default::default()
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
        ledger: None,
        // AMOEBA_METRICS_BIND_ADDR turns on /metrics without a config file.
        metrics: amoeba::config::settings::MetricsSettings::from_env(|k| std::env::var(k).ok()),
    };
    // AMOEBA_OAUTH_ENABLED=false keeps the OAuth server off with a domain.
    let oauth_enabled_set = match std::env::var("AMOEBA_OAUTH_ENABLED") {
        Ok(v) if v == "0" || v.eq_ignore_ascii_case("false") => {
            config.oauth.enabled = false;
            true
        }
        _ => false,
    };
    config.apply_domain(oauth_enabled_set);
    config.validate()?;
    Ok(config)
}
