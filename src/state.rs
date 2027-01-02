//! Shared application state: config catalog, runtime tracking, auth engine.

use crate::apps::build::BuildProgress;
use crate::apps::state::{AppLifecycleSnapshot, AppLifecycleState};
use crate::auth::JwtEngine;
use crate::auth::idp_sessions::IdpSession;
use crate::auth::issued::IssuedTokenStore;
use crate::auth::revocation::RevocationStore;
use crate::auth::users::{DisableReason, Disabled};
use crate::config::schema::{ServiceCatalog, ServiceConfig};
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

/// The result of [`AppState::disable_user`] or [`AppState::enable_user`].
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct AccessChange {
    pub user: String,
    pub disabled: bool,
    pub personal_tokens_revoked: usize,
    pub connections_revoked: usize,
    /// The `jti` of every personal and OAuth token revoked, for the log.
    #[serde(skip)]
    pub revoked: Vec<String>,
}

impl AccessChange {
    fn unchanged(user: &str, disabled: bool) -> Self {
        Self {
            user: user.to_string(),
            disabled,
            personal_tokens_revoked: 0,
            connections_revoked: 0,
            revoked: Vec::new(),
        }
    }

    /// Stands in for the ledger row of a disable: who, by whom, and what was
    /// revoked, by `jti` only.
    fn log_disable(&self, by: &str, saved: bool) {
        tracing::info!(
            user = %self.user,
            by = %by,
            personal_tokens = self.personal_tokens_revoked,
            connections = self.connections_revoked,
            revoked = %self.revoked.join(","),
            saved,
            "🚫 user disabled"
        );
    }
}

/// The result of [`AppState::disable_leaver`].
#[derive(Debug, PartialEq, Eq)]
pub enum LeaverChange {
    Ended,
    AlreadyDisabled,
    /// The user signed in again after the refusal; nothing changed.
    SignedInAgain,
}

#[derive(Debug)]
pub enum AccessChangeError {
    NotFound,
    /// Disabling would leave no enabled admin.
    LastAdmin,
    /// `users.json` could not be read or written; nothing changed.
    Unavailable(String),
    /// The user is disabled and their tokens revoked in memory, but
    /// `users.json` was not written: after a restart they would be enabled
    /// again. Retrying the disable writes it.
    NotSaved {
        change: AccessChange,
        error: String,
        user_found: bool,
    },
}

/// How soon the gateway notices a change `amoeba-admin` made.
const USERS_FILE_POLL: Duration = Duration::from_secs(2);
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
    /// Whether an admin has locked the gateway down, and the decoy key
    /// ([`crate::lockdown`]).
    pub lockdown: Arc<crate::lockdown::Lockdown>,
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
        // socket proxy such as `tcp://10.214.213.2:2375` works; unset, it is
        // the local socket. `connect_with_local_defaults` ignored `tcp://`.
        let docker = Docker::connect_with_defaults()
            .inspect_err(|e| warn!("failed to connect to local Docker Engine: {e}; container/compose drivers will be unavailable until this is fixed"))
            .ok();

        let config_dir = config_dir_of(config_path);
        // First: it removes stored sign-ins that are read below.
        let lockdown = crate::lockdown::Lockdown::open(&config_dir).unwrap_or_else(|e| {
            tracing::error!("{e}; refusing all traffic");
            crate::lockdown::Lockdown::closed(&config_dir)
        });
        let initial_drivers = driver::build_all(&initial_catalog, &config_dir, docker.clone());

        // A bare `reqwest::Client::new()` has no timeout at all, so a backend that
        // never responds (or a connection that's silently dropped rather than
        // actively refused) would hang the proxied request forever.
        // Use a read (inactivity) timeout, not a total wall-clock timeout: a total
        // timeout would guillotine long-lived SSE streams once the deadline is hit,
        // whereas a read timeout only fires when the upstream sends nothing for the
        // configured window — exactly what scale-to-zero needs to know.
        let http_client = upstream_client(false)
            .build()
            .expect("failed to build upstream HTTP client");
        let catalog_http_client = upstream_client(true)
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
            lockdown: Arc::new(lockdown),
            users_file: users_file.to_string(),
            catalog_path: config_path.to_string(),
            config_dir,
            docker,
        });

        // Disabled and deleted users stay so across restarts: users.json
        // holds it.
        let mut users = crate::auth::users::UserStore::load(users_file).map_err(|e| e.to_string());
        if state.users_live_elsewhere()
            && let Ok(users) = &mut users
        {
            users.forget_ended_tokens();
        }
        for store in state.user_cutoff_stores() {
            store.load_user_cutoffs(users.as_ref().map_err(Clone::clone));
        }

        if let Some(at) = state.lockdown.record().tokens_valid_after {
            for store in state.user_cutoff_stores() {
                store.refuse_everything_before(at);
            }
        }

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
            // An app that is gone leaves no address to one of the same name.
            for (key, runtime) in &runtimes {
                if !new_catalog.services.contains_key(key) {
                    runtime.clear_resolved_host();
                }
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

/// The settings of the client apps are called with; `catalog`: of the one for
/// access catalogs, which goes straight to the app and nowhere else.
fn upstream_client(catalog: bool) -> reqwest::ClientBuilder {
    let client = reqwest::Client::builder()
        .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
        .read_timeout(UPSTREAM_READ_TIMEOUT);
    if catalog {
        client
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
    } else {
        client
    }
}

impl AppState {
    /// The client to call `service` at `host` with, and the host to put in the
    /// URL. An app reached by address is still called by its configured name,
    /// for the `Host` it sees and the redirects it answers with, but by a
    /// client of its own that has the address for that name and never asks
    /// DNS for it. The client is kept in `runtime` while the address holds.
    pub fn app_client(
        &self,
        runtime: &ServiceRuntimeState,
        service: &ServiceConfig,
        host: &str,
        catalog: bool,
    ) -> Result<(reqwest::Client, String), String> {
        let shared = if catalog {
            &self.catalog_http_client
        } else {
            &self.http_client
        };
        let name = driver::configured_host(service).filter(|name| name != host);
        let (Some(name), Ok(ip)) = (name, host.parse::<std::net::IpAddr>()) else {
            return Ok((shared.clone(), host.to_string()));
        };
        let client = runtime.client_for(&name, ip, catalog, || {
            upstream_client(catalog)
                // A proxy would be given the name, not the address.
                .no_proxy()
                // Port 0: the URL's.
                .resolve(&name, std::net::SocketAddr::new(ip, 0))
                .build()
                .map_err(|e| format!("cannot build a client for '{name}': {e}"))
        })?;
        Ok((client, name))
    }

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

    /// Stops every app, for a lockdown: a stolen way into one must not go on
    /// working behind the gateway.
    pub async fn stop_all_apps(&self) {
        let drivers = self.drivers.load_full();
        for (app, driver) in drivers.iter() {
            match driver.stop().await {
                Ok(()) => {
                    if let Some(runtime) = self.runtime_states.load().get(app) {
                        runtime.mark_stopped();
                    }
                }
                Err(e) => warn!(app = %app, "could not stop the app for the lockdown: {e}"),
            }
        }
    }

    /// The stores that refuse a user's tokens by `sub`: the one the JWT
    /// engine checks, and the state's if it is another.
    fn user_cutoff_stores(&self) -> Vec<&RevocationStore> {
        let mut stores: Vec<&RevocationStore> = self.jwt_engine.revocation_store.iter().collect();
        stores.extend(self.revocation_store.iter());
        stores
    }

    /// Whether all of `user`'s tokens are refused in memory.
    fn is_cut_off(&self, user: &str) -> bool {
        self.user_cutoff_stores()
            .iter()
            .any(|s| s.user_cutoff(user).is_some_and(|c| c.disabled))
    }

    /// Whether an admin disabled `user`, saved or not.
    fn is_cut_off_by_admin(&self, user: &str) -> bool {
        self.user_cutoff_stores()
            .iter()
            .any(|s| s.user_cutoff(user).is_some_and(|c| c.by_admin))
    }

    /// Refuses all of `user`'s tokens, in memory, until an admin enables them.
    fn cut_off_by_admin(&self, user: &str, now: u64) {
        self.cut_off_user(user, true, now);
        for store in self.user_cutoff_stores() {
            store.set_disabled_by_admin(user);
        }
    }

    /// Refuses `user`'s tokens issued up to `valid_after` (all of them
    /// while `disabled`), in memory, at once.
    pub fn cut_off_user(&self, user: &str, disabled: bool, valid_after: u64) {
        for store in self.user_cutoff_stores() {
            store.set_user_cutoff(user, disabled, valid_after);
        }
    }

    /// Disables a user: no sign-in, no new token, and every token they hold
    /// refused, whatever kind (console, personal incl. `admin`, OAuth,
    /// delegated). The refusal is in memory before `users.json` is written,
    /// so a failed write still stops the user until a restart
    /// ([`AccessChangeError::NotSaved`]). The last enabled admin cannot be
    /// disabled. `by` is who asked, kept with the disable and logged.
    pub async fn disable_user(
        &self,
        user: &str,
        by: &str,
    ) -> Result<AccessChange, AccessChangeError> {
        use crate::routing::admin::{enabled_admin_count, is_admin, lock_users};
        // Without a revocation store nothing would refuse their tokens.
        if self.user_cutoff_stores().is_empty() {
            return Err(AccessChangeError::Unavailable(
                "token revocation is not configured".to_string(),
            ));
        }
        let now = crate::auth::issued::now_secs();
        // Without the file lock nothing is written, but the user is stopped.
        let (guard, file_lock) = lock_users(&self.users_file).await;
        let (saved, existed) = match crate::auth::users::UserStore::load(&self.users_file) {
            Ok(mut store) => {
                if store
                    .users
                    .get(user)
                    .is_some_and(|u| is_admin(u) && !u.is_disabled())
                    && enabled_admin_count(&store) <= 1
                {
                    return Err(AccessChangeError::LastAdmin);
                }
                let Some(u) = store.users.get_mut(user) else {
                    return Err(AccessChangeError::NotFound);
                };
                // Also over a sweep's disable: signing in no longer ends it.
                if u.disabled.is_none() || u.may_return_by_sign_in() {
                    u.disabled = Some(Disabled {
                        at: u.disabled.as_ref().map_or(now, |d| d.at),
                        reason: DisableReason::Admin,
                        by: (!by.is_empty()).then(|| by.to_string()),
                    });
                }
                u.tokens_valid_after = Some(u.tokens_valid_after.unwrap_or(0).max(now));
                self.cut_off_by_admin(user, now);
                let saved = match &file_lock {
                    Ok(_) => store.save(&self.users_file).map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                };
                (saved, true)
            }
            // Whether the user exists is unknown: refuse their tokens anyway.
            Err(e) => {
                self.cut_off_by_admin(user, now);
                (Err(e.to_string()), false)
            }
        };
        drop((file_lock, guard));
        let change = self.end_access_of(user, true, false).await;
        change.log_disable(by, saved.is_ok());
        match saved {
            Ok(()) => Ok(change),
            Err(error) => Err(AccessChangeError::NotSaved {
                change,
                error,
                user_found: existed,
            }),
        }
    }

    /// Disables a user whose identity provider turned down their refresh
    /// token `refused`, until they sign in with it again
    /// ([`Self::restore_returned`]). Unlike [`Self::disable_user`] it writes
    /// `users.json` first, since only a disable whose reason is on record may
    /// end that way. If the write fails nothing changes and the refused token
    /// stays stored, so the next check tries again.
    pub async fn disable_leaver(
        &self,
        user: &str,
        refused: &IdpSession,
    ) -> Result<LeaverChange, AccessChangeError> {
        use crate::routing::admin::{enabled_admin_count, is_admin, lock_users};
        let unavailable = |e: String| AccessChangeError::Unavailable(e);
        if self.user_cutoff_stores().is_empty() {
            return Err(unavailable("token revocation is not configured".into()));
        }
        // Held to the end: a sign-in waits for it before it gets a token
        // ([`Self::restore_returned`]), so none of its tokens is ended here.
        let (guard, file_lock) = lock_users(&self.users_file).await;
        let file_lock = file_lock.map_err(|e| unavailable(e.to_string()))?;
        let now = crate::auth::issued::now_secs();
        let mut store = crate::auth::users::UserStore::load(&self.users_file)
            .map_err(|e| unavailable(e.to_string()))?;
        let one_admin = enabled_admin_count(&store) <= 1;
        let Some(u) = store.users.get_mut(user) else {
            return Err(AccessChangeError::NotFound);
        };
        // In memory only: an admin's disable that could not be saved. It
        // stays the admin's, so no sign-in can end it.
        if u.is_disabled() || self.is_cut_off(user) {
            return Ok(LeaverChange::AlreadyDisabled);
        }
        let session = self.providers.get().and_then(|p| p.sessions.get(user));
        if session.as_ref() != Some(refused) {
            return Ok(LeaverChange::SignedInAgain);
        }
        if is_admin(u) && one_admin {
            return Err(AccessChangeError::LastAdmin);
        }
        u.disabled = Some(Disabled {
            at: now,
            reason: DisableReason::IdpRefused,
            by: None,
        });
        u.tokens_valid_after = Some(u.tokens_valid_after.unwrap_or(0).max(now));
        store
            .save(&self.users_file)
            .map_err(|e| unavailable(e.to_string()))?;
        self.cut_off_user(user, true, now);
        drop(file_lock);
        let change = self.end_access_of(user, true, true).await;
        // Not that of a sign-in under way, which is stored without the guard.
        if let Some(providers) = self.providers.get() {
            providers.sessions.remove_if(user, refused);
        }
        drop(guard);
        change.log_disable("identity provider", true);
        Ok(LeaverChange::Ended)
    }

    /// Enables a user disabled by [`Self::disable_leaver`], now that they
    /// signed in with their identity provider again; anyone else, disabled by
    /// an admin included, is left as they are. Returns once a token issued
    /// now is newer than the cutoff.
    pub async fn restore_returned(&self, user: &str) -> Result<(), AccessChangeError> {
        self.enable(user, "their own sign-in", true).await?;
        // Asked of the cutoff, since another sign-in may have enabled them
        // just now.
        self.wait_past_cutoff(user).await;
        Ok(())
    }

    /// Returns once a token issued now for `user` is accepted: one from the
    /// second of the cutoff itself is refused.
    pub async fn wait_past_cutoff(&self, user: &str) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let cut_this_second = self.user_cutoff_stores().iter().any(|s| {
            s.user_cutoff(user)
                .is_some_and(|c| c.valid_after >= now.as_secs())
        });
        if cut_this_second {
            let past = Duration::from_nanos(now.subsec_nanos().into());
            tokio::time::sleep(Duration::from_secs(1) - past).await;
        }
    }

    /// In JWKS mode the identity provider has the users, and its tokens are not
    /// those a `users.json` left over from before ended.
    pub fn users_live_elsewhere(&self) -> bool {
        matches!(self.jwt_engine.mode, crate::auth::AuthMode::Jwks { .. })
    }

    /// Refuses `user`'s tokens issued up to `valid_after`, in memory, at once.
    /// Whether they are disabled does not change.
    pub fn refuse_tokens_before(&self, user: &str, valid_after: u64) {
        for store in self.user_cutoff_stores() {
            store.raise_user_cutoff(user, valid_after);
        }
    }

    /// Refuses `user`'s tokens issued up to `valid_after` and ends the personal
    /// tokens and AI app connections from until then. The caller has written
    /// the cutoff to `users.json`.
    pub async fn end_access_before(&self, user: &str, valid_after: u64) {
        self.refuse_tokens_before(user, valid_after);
        if let Some(oauth) = self.oauth.get() {
            oauth.codes.revoke_user(user);
            for grant in oauth.grants.list(Some(user)) {
                if grant.created_at <= valid_after
                    && let Some(gone) = oauth.grants.revoke(&grant.id)
                {
                    self.revoke_access_tokens(&gone.live_access_tokens()).await;
                }
            }
        }
        for token in self.issued_tokens.list_personal(Some(user)).await {
            if token.issued_at <= valid_after
                && let Some(gone) = self.issued_tokens.remove_personal(&token.jti).await
            {
                self.revoke_access_tokens(&[gone.jti]).await;
            }
        }
    }

    /// Ends the tokens `users.json` says are over and this process still
    /// takes: `amoeba-admin` writes there. The gateway's own changes are in
    /// memory by the time the lock is free, or end the same tokens twice.
    async fn follow_users_file(&self) -> Result<(), crate::auth::users::UserStoreError> {
        let _guard = crate::routing::admin::users_lock().lock().await;
        let store = crate::auth::users::UserStore::load(&self.users_file)?;
        for name in store.users.keys().chain(store.deleted.keys()) {
            let Some(valid_after) = store.tokens_valid_after(name) else {
                continue;
            };
            let behind = self.user_cutoff_stores().iter().any(|s| {
                s.user_cutoff(name)
                    .is_none_or(|c| c.valid_after < valid_after)
            });
            if behind {
                self.end_access_before(name, valid_after).await;
                tracing::info!(user = %name, "tokens ended on the server are refused");
            }
        }
        Ok(())
    }

    /// Calls [`Self::follow_users_file`] whenever the file changed, for as long
    /// as the gateway runs. By its time, not a file watch: every save replaces
    /// the file, and a watch would stay on the old one.
    pub fn spawn_users_file_follower(self: &Arc<Self>) {
        if self.users_live_elsewhere() {
            return;
        }
        let state = self.clone();
        tokio::spawn(async move {
            let mut timer = tokio::time::interval(USERS_FILE_POLL);
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let (mut seen, mut unreadable) = (None, None);
            loop {
                timer.tick().await;
                let changed = std::fs::metadata(&state.users_file)
                    .and_then(|m| m.modified())
                    .ok();
                if changed == seen {
                    continue;
                }
                match state.follow_users_file().await {
                    Ok(()) => seen = changed,
                    // Tried again each time, but said once per change.
                    Err(e) if unreadable != changed => {
                        warn!("cannot read the users file to follow a change: {e}");
                        unreadable = changed;
                    }
                    Err(_) => {}
                }
            }
        });
    }

    /// Enables a disabled user again. Their tokens from before stay refused:
    /// the cutoff moves to now, and whatever was issued while they were
    /// disabled is revoked. Written to `users.json` first; if that fails the
    /// user stays disabled. A user who is not disabled is left alone.
    pub async fn enable_user(
        &self,
        user: &str,
        by: &str,
    ) -> Result<AccessChange, AccessChangeError> {
        self.enable(user, by, false).await
    }

    /// Both ways of enabling a user. `returning`: they signed in themselves,
    /// which ends only a disable that allows it, and keeps the IdP session
    /// they just got.
    async fn enable(
        &self,
        user: &str,
        by: &str,
        returning: bool,
    ) -> Result<AccessChange, AccessChangeError> {
        // Held until the runtime cutoff is set, so a disable cannot fall in
        // between and be undone in memory. The clock is read under it: tokens
        // signed while this waited are cut off too.
        let (guard, file_lock) = crate::routing::admin::lock_users(&self.users_file).await;
        let file_lock = file_lock.map_err(|e| AccessChangeError::Unavailable(e.to_string()))?;
        let now = crate::auth::issued::now_secs();
        let mut store = crate::auth::users::UserStore::load(&self.users_file)
            .map_err(|e| AccessChangeError::Unavailable(e.to_string()))?;
        let in_memory = self.is_cut_off(user);
        let Some(u) = store.users.get_mut(user) else {
            return Err(AccessChangeError::NotFound);
        };
        let applies = if returning {
            // Not what users.json says alone: an admin's disable on top of the
            // check's may have failed to be saved.
            u.may_return_by_sign_in() && !self.is_cut_off_by_admin(user)
        } else {
            u.is_disabled() || in_memory
        };
        if !applies {
            return Ok(AccessChange::unchanged(user, u.is_disabled()));
        }
        u.disabled = None;
        u.tokens_valid_after = Some(u.tokens_valid_after.unwrap_or(0).max(now));
        store
            .save(&self.users_file)
            .map_err(|e| AccessChangeError::Unavailable(e.to_string()))?;
        drop(file_lock);
        let change = self.end_access_of(user, false, returning).await;
        self.cut_off_user(user, false, now);
        drop(guard);
        tracing::info!(user = %user, by = %by, "✅ user enabled; tokens from before stay refused");
        Ok(change)
    }

    /// Revokes every token and connection `user` holds: unredeemed OAuth
    /// codes, grants and their access tokens, personal tokens, and the IdP
    /// session unless `keep_session`. Codes go first, so none becomes a grant
    /// after the grants went.
    async fn end_access_of(&self, user: &str, disabled: bool, keep_session: bool) -> AccessChange {
        let mut change = AccessChange::unchanged(user, disabled);
        if let Some(oauth) = self.oauth.get() {
            oauth.codes.revoke_user(user);
            for grant in oauth.grants.revoke_user(user) {
                let live = grant.live_access_tokens();
                self.revoke_access_tokens(&live).await;
                change.connections_revoked += 1;
                change.revoked.extend(live);
            }
        }
        let personal = self.issued_tokens.remove_personal_of(user).await;
        self.revoke_access_tokens(&personal).await;
        change.personal_tokens_revoked = personal.len();
        change.revoked.extend(personal);
        if let Some(providers) = self.providers.get().filter(|_| !keep_session) {
            providers.sessions.remove(user);
        }
        change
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

pub fn config_dir_of(config_path: &str) -> PathBuf {
    Path::new(config_path)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}
