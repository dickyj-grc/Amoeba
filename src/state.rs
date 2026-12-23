//! Shared application state: config catalog, runtime tracking, auth engine.

use crate::apps::build::BuildProgress;
use crate::apps::state::{AppLifecycleSnapshot, AppLifecycleState};
use crate::auth::JwtEngine;
use crate::auth::issued::IssuedTokenStore;
use crate::auth::revocation::RevocationStore;
use crate::config::schema::ServiceCatalog;
use crate::config::watcher::{load_catalog, spawn_file_watcher};
use crate::lifecycle::container::ServiceRuntimeState;
use crate::lifecycle::driver::{self, ServiceDriver};
use crate::lifecycle::reaper::spawn_reaper_thread;
use arc_swap::ArcSwap;
use bollard::Docker;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const UPSTREAM_READ_TIMEOUT: Duration = Duration::from_secs(30);

pub struct AppState {
    pub catalog: ArcSwap<ServiceCatalog>,
    pub runtime_states: ArcSwap<HashMap<String, Arc<ServiceRuntimeState>>>,
    pub app_states: ArcSwap<HashMap<String, Arc<AppLifecycleState>>>,
    pub drivers: ArcSwap<HashMap<String, Arc<ServiceDriver>>>,
    pub jwt_engine: Arc<JwtEngine>,
    pub revocation_store: Option<RevocationStore>,
    /// Metadata of service tokens issued by the console, kept next to the
    /// catalog as `issued_tokens.json`.
    pub issued_tokens: IssuedTokenStore,
    /// The latest source build per app name, for progress and cancel.
    pub builds: std::sync::Mutex<HashMap<String, Arc<BuildProgress>>>,
    pub http_client: reqwest::Client,
    pub(crate) catalog_http_client: reqwest::Client,
    /// Rate limits for sign-ins and per-caller requests.
    pub limits: crate::routing::ratelimit::Limits,
    /// Authorization servers named in each service's OAuth Protected
    /// Resource Metadata; set once at startup.
    pub authorization_servers: std::sync::OnceLock<Vec<String>>,
    /// Amoeba's own OAuth authorization server, when `[oauth]` is enabled;
    /// set once at startup.
    pub oauth: std::sync::OnceLock<Arc<crate::oauth::OAuthServer>>,
    /// The work ledger, when `[ledger]` is configured.
    pub ledger: std::sync::OnceLock<Arc<crate::ledger::Ledger>>,
    /// `[[auth.providers]]`: sign-in with an identity provider and ID-JAG
    /// issuers; set once at startup.
    pub providers: std::sync::OnceLock<Arc<crate::auth::providers::Providers>>,
    /// MCP tasks still running per service, which keep the app awake
    /// ([`crate::lifecycle::tasks`]); `open_tasks.json` next to the catalog.
    pub tasks: Arc<crate::lifecycle::tasks::TaskTracker>,
    /// Approved MCP tool definitions for the zero-idle hub's search
    /// ([`crate::apps::hub`]); `tool_index.json` next to the catalog.
    pub tool_index: crate::apps::hub::ToolIndex,
    /// `POST /mcp`'s upstream tool lists and MCP sessions, per caller
    /// ([`crate::routing::installed_mcp`]).
    pub installed_mcp: crate::routing::installed_mcp::McpCache,
    /// Seals the `requestState` of MCP multi round-trip requests on `/mcp`
    /// and `/mcp/hub` ([`crate::routing::mcp_protocol`]).
    pub mcp_state: crate::routing::mcp_protocol::StateSigner,
    /// The most recent external requests, one record each
    /// ([`crate::metering::request_log`]).
    pub requests: crate::metering::request_log::RequestLog,
    /// Prometheus metrics fed from those records, when `[metrics]` is
    /// configured; set once at startup ([`crate::metering::metrics`]).
    pub metrics: std::sync::OnceLock<Arc<crate::metering::metrics::Metrics>>,
    /// What each user's agent session read recently, to stop a call that
    /// would leak it ([`crate::routing::flow`]).
    pub flow: crate::routing::flow::FlowGuard,
    /// Risky calls waiting for the user's yes, and who decides
    /// ([`crate::routing::confirm`]).
    pub confirm: crate::routing::confirm::Confirmations,
    /// Where install by name looks names up ([`crate::apps::by_name`]);
    /// unset reads `AMOEBA_MCP_REGISTRY_URL`, `AMOEBA_NPM_REGISTRY_URL` and
    /// `AMOEBA_PYPI_URL`. Tests point it at a mock.
    pub package_sources: std::sync::OnceLock<crate::apps::by_name::PackageSources>,
    /// When each pinned MCP app's tool list was last read.
    tool_checks: std::sync::Mutex<HashMap<String, std::time::Instant>>,
    pub users_file: String,
    pub catalog_path: String,
    config_dir: PathBuf,
    docker: Option<Docker>,
}

impl AppState {
    pub fn new(
        config_path: &str,
        users_file: &str,
        jwt_engine: Arc<JwtEngine>,
        revocation_store: Option<RevocationStore>,
    ) -> Arc<Self> {
        let initial_catalog = load_catalog(config_path).unwrap_or_else(|_| ServiceCatalog {
            version: 1,
            machines: HashMap::new(),
            scheduling: None,
            max_services_per_tenant: None,
            services: HashMap::new(),
        });

        let initial_runtimes = initial_catalog
            .services
            .keys()
            .map(|key| (key.clone(), Arc::new(ServiceRuntimeState::new())))
            .collect();

        let initial_app_states = initial_catalog
            .services
            .iter()
            .filter(|(_, service)| service.external.is_none())
            .map(|(key, _)| (key.clone(), Arc::new(AppLifecycleState::installed())))
            .collect();

        // Connecting is best-effort: a missing/unreachable Docker socket must not
        // stop the whole gateway from starting (e.g. proxying to already-running,
        // externally-managed backends still works). Container-workload drivers
        // simply fail closed on first use when this is `None`.
        // `connect_with_defaults` honours `DOCKER_HOST` (`unix://`, `tcp://`,
        // `http://`), as the `docker` CLI the other drivers run does, so a
        // socket proxy such as `tcp://socket-proxy:2375` works; unset, it is
        // the local socket. `connect_with_local_defaults` ignored `tcp://`.
        let docker = Docker::connect_with_defaults()
            .inspect_err(|e| warn!("failed to connect to local Docker Engine: {e}; container/compose drivers will be unavailable until this is fixed"))
            .ok();

        let config_dir = config_dir_of(config_path);
        let initial_drivers = driver::build_all(&initial_catalog, &config_dir, docker.clone());

        // A bare `reqwest::Client::new()` has no timeout at all, so a backend that
        // never responds (or a connection that's silently dropped rather than
        // actively refused) would hang the proxied request forever.
        // Use a read (inactivity) timeout, not a total wall-clock timeout: a total
        // timeout would guillotine long-lived SSE streams once the deadline is hit,
        // whereas a read timeout only fires when the upstream sends nothing for the
        // configured window — exactly what scale-to-zero needs to know.
        let upstream_client = || {
            reqwest::Client::builder()
                .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
                .read_timeout(UPSTREAM_READ_TIMEOUT)
        };
        let http_client = upstream_client()
            .build()
            .expect("failed to build upstream HTTP client");
        let catalog_http_client = upstream_client()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("failed to build catalog HTTP client");

        let state = Arc::new(Self {
            catalog: ArcSwap::from_pointee(initial_catalog),
            runtime_states: ArcSwap::from_pointee(initial_runtimes),
            app_states: ArcSwap::from_pointee(initial_app_states),
            drivers: ArcSwap::from_pointee(initial_drivers),
            jwt_engine,
            revocation_store,
            issued_tokens: IssuedTokenStore::persistent(config_dir.join("issued_tokens.json")),
            builds: std::sync::Mutex::new(HashMap::new()),
            http_client,
            catalog_http_client,
            limits: Default::default(),
            authorization_servers: Default::default(),
            oauth: Default::default(),
            ledger: Default::default(),
            providers: Default::default(),
            tasks: Arc::new(crate::lifecycle::tasks::TaskTracker::persistent(
                config_dir.join("open_tasks.json"),
            )),
            tool_index: crate::apps::hub::ToolIndex::persistent(config_dir.join("tool_index.json")),
            installed_mcp: Default::default(),
            mcp_state: Default::default(),
            requests: Default::default(),
            metrics: Default::default(),
            flow: Default::default(),
            confirm: Default::default(),
            package_sources: Default::default(),
            tool_checks: Default::default(),
            users_file: users_file.to_string(),
            catalog_path: config_path.to_string(),
            config_dir,
            docker,
        });

        Self::watch_config(state.clone(), config_path.to_string());
        spawn_reaper_thread(state.clone());
        Self::spawn_initial_readiness_probes(state.clone());

        state
    }

    fn watch_config(state: Arc<Self>, path: String) {
        let owner = Arc::downgrade(&state);
        spawn_file_watcher(path, owner, move |new_catalog| {
            state.apply_catalog(new_catalog)
        });
    }

    /// Re-reads the catalog file and applies it. Handlers that write the
    /// catalog call this so the change is live before they respond, instead of
    /// waiting for the file watcher, which can lag or (on some macOS setups)
    /// never fire.
    pub fn reload_catalog(&self) -> Result<(), String> {
        let catalog = load_catalog(&self.catalog_path).map_err(|e| e.to_string())?;
        self.apply_catalog(catalog);
        Ok(())
    }

    /// Swaps in a new catalog, adding runtime and lifecycle state for new
    /// services and rebuilding drivers.
    ///
    /// The state maps are updated with `rcu`, which retries on a concurrent
    /// write. A plain load-then-store here raced the install handler: the
    /// catalog watcher's reload could write back a map from just before
    /// `set_app_state`, so the readiness probe updated a state no request
    /// read, and the app looked "installed" forever.
    fn apply_catalog(&self, new_catalog: ServiceCatalog) {
        self.runtime_states.rcu(|current| {
            let mut runtimes = (**current).clone();
            for key in new_catalog.services.keys() {
                runtimes
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(ServiceRuntimeState::new()));
            }
            runtimes
        });
        self.app_states.rcu(|current| {
            let mut states = (**current).clone();
            states.retain(|key, _| {
                new_catalog
                    .services
                    .get(key)
                    .is_none_or(|service| service.external.is_none())
            });
            for (key, service) in &new_catalog.services {
                if service.external.is_some() {
                    continue;
                }
                states
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(AppLifecycleState::installed()));
            }
            states
        });

        let new_drivers = driver::build_all(&new_catalog, &self.config_dir, self.docker.clone());

        self.catalog.store(Arc::new(new_catalog));
        self.drivers.store(Arc::new(new_drivers));
    }
}

impl AppState {
    /// Whether `name`'s tool list was read within `within`.
    pub fn tool_check_is_recent(&self, name: &str, within: Duration) -> bool {
        self.tool_checks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .is_some_and(|t| t.elapsed() < within)
    }

    pub fn record_tool_check(&self, name: &str, at: std::time::Instant) {
        self.tool_checks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_string(), at);
    }

    pub fn forget_tool_check(&self, name: &str) {
        self.tool_checks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name);
    }

    /// Where the state files next to the catalog live.
    /// The Docker Engine client, when the gateway could connect at startup.
    pub fn docker(&self) -> Option<&Docker> {
        self.docker.as_ref()
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// The gateway's public origin: the fixed `oauth.public_url` when OAuth
    /// is on, else what the forwarding headers say.
    pub fn public_origin(&self, headers: &axum::http::HeaderMap) -> String {
        match self.oauth.get() {
            Some(oauth) => oauth.issuer().to_string(),
            None => crate::routing::resource_metadata::public_origin(headers),
        }
    }

    /// Revokes everything a user's OAuth grants issued: refresh tokens at
    /// once, and their unexpired access tokens through the revocation list.
    pub async fn revoke_oauth_for_user(&self, user: &str) {
        let Some(oauth) = self.oauth.get() else {
            return;
        };
        for grant in oauth.grants.revoke_user(user) {
            self.revoke_access_tokens(&grant.live_access_tokens()).await;
        }
    }

    /// Ends a user's current OAuth access tokens but keeps their connected
    /// apps, so the next refresh carries their new roles.
    pub async fn revoke_oauth_access_tokens_for_user(&self, user: &str) {
        let Some(oauth) = self.oauth.get() else {
            return;
        };
        let jtis = oauth.grants.take_access_tokens_of_user(user);
        self.revoke_access_tokens(&jtis).await;
    }

    /// Ends every personal token (`/auth/mcp-token`) a user holds, e.g.
    /// after their roles or password change, so none keeps old rights.
    pub async fn revoke_personal_tokens_for_user(&self, user: &str) {
        let jtis = self.issued_tokens.remove_personal_of(user).await;
        self.revoke_access_tokens(&jtis).await;
    }

    pub async fn revoke_access_tokens(&self, jtis: &[String]) {
        if let Some(store) = &self.revocation_store {
            for jti in jtis {
                store.revoke(jti.clone()).await;
            }
        }
    }

    /// Read the lifecycle state for a service, if one exists.
    pub fn app_state(&self, name: &str) -> Option<Arc<AppLifecycleState>> {
        self.app_states.load().get(name).cloned()
    }

    /// Set or replace the lifecycle state for a service.
    pub fn set_app_state(&self, name: &str, app_state: Arc<AppLifecycleState>) {
        self.app_states.rcu(|current| {
            let mut states = (**current).clone();
            states.insert(name.to_string(), app_state.clone());
            states
        });
    }

    /// Forgets an uninstalled app's lifecycle state.
    pub fn remove_app_state(&self, name: &str) {
        self.app_states.rcu(|current| {
            let mut states = (**current).clone();
            states.remove(name);
            states
        });
    }

    /// Return serializable snapshots of all tracked app states.
    pub fn app_state_snapshots(&self) -> HashMap<String, AppLifecycleSnapshot> {
        self.app_states
            .load()
            .iter()
            .map(|(k, v)| (k.clone(), v.snapshot()))
            .collect()
    }

    fn spawn_initial_readiness_probes(state: Arc<Self>) {
        let names: Vec<String> = state.app_states.load().keys().cloned().collect();
        for name in names {
            crate::apps::manager::spawn_readiness_probe(state.clone(), name, "gateway_start");
        }
    }
}

fn config_dir_of(config_path: &str) -> PathBuf {
    Path::new(config_path)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}
