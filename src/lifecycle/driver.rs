//! Dispatches a service's container lifecycle to the driver implied by its
//! workload: a single container via the Docker Engine API (`bollard`,
//! `docker_container.rs`), or a multi-container stack via the `docker
//! compose` CLI (`compose.rs`). Built once per service at catalog load/reload
//! time (see `state.rs`), mirroring how `runtime_states` is built alongside
//! the catalog.
//!
//! Not to be confused with `lifecycle::container`, which is unrelated runtime
//! bookkeeping (cooldown timers, connection counts) — no Docker calls there.

use super::address::{AppAddress, Held, Owner, Since};
use super::apple_container::AppleContainerDriver;
use super::compose::ComposeDriver;
use super::container::{ServiceRuntimeState, port_answers};
use super::docker_container::DockerContainerDriver;
use super::sandbox;
use crate::config::schema::{ContainerSpec, ServiceCatalog, ServiceConfig, StackMode};
use bollard::Docker;
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Directory secret references (`env_from_secret`) are resolved relative to.
/// Overridable via `AMOEBA_SECRETS_DIR` for tests/non-default deployments.
fn secrets_dir() -> String {
    std::env::var("AMOEBA_SECRETS_DIR").unwrap_or_else(|_| "/etc/amoeba/secrets".to_string())
}

/// Container label holding [`spec_fingerprint`] of what the container was
/// created with. A container whose label differs (or is missing) was made
/// from an older spec, e.g. before a reinstall changed its image, command or
/// env, so drivers recreate it instead of restarting it.
pub(super) const SPEC_LABEL: &str = SPEC_LABEL_NAME;
/// [`SPEC_LABEL`], for checks outside the drivers.
pub const SPEC_LABEL_NAME: &str = "amoeba.spec";

/// A stable hash (FNV-1a, 64-bit) of a container's creation settings. Stable
/// across builds and Rust versions, unlike `DefaultHasher`.
pub(super) fn spec_fingerprint<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        // A separator keeps ["ab", "c"] apart from ["a", "bc"].
        for byte in part.bytes().chain([0]) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("{hash:016x}")
}

/// Reads each `env_from_secret` reference from disk (`<secrets_dir>/<value>`,
/// trimmed) at call time. Deliberately not cached: values are resolved fresh
/// on every `ensure_started`, and are never written back into a generated
/// compose file or Amoeba's own config, only ever into the live container/
/// subprocess environment.
pub(super) fn resolve_env_from_secret(
    env_from_secret: &HashMap<String, String>,
) -> Result<Vec<(String, String)>, DriverError> {
    resolve_secret_map(Path::new(&secrets_dir()), env_from_secret).map_err(DriverError::Unavailable)
}

/// Reads proxy-injected secrets from the secrets directory. The returned
/// pairs are `(secret key, plaintext)`. Values are trimmed and never logged
/// by this function.
pub fn resolve_proxy_secrets(
    header_from_secret: &HashMap<String, String>,
) -> Result<Vec<(String, String)>, String> {
    resolve_secret_map(Path::new(&secrets_dir()), header_from_secret)
}

/// Reads one `"<service>/<key>"` secret reference. Trimmed; never logged.
pub fn resolve_secret_ref(secret_ref: &str) -> Result<String, String> {
    resolve_secret_ref_at(Path::new(&secrets_dir()), secret_ref)
}

pub(crate) fn resolve_secret_ref_at(dir: &Path, secret_ref: &str) -> Result<String, String> {
    let map = HashMap::from([(secret_ref.to_string(), secret_ref.to_string())]);
    let mut resolved = resolve_secret_map(dir, &map)?;
    Ok(resolved.pop().map(|(_, value)| value).unwrap_or_default())
}

fn resolve_secret_map(
    dir: &Path,
    secrets: &HashMap<String, String>,
) -> Result<Vec<(String, String)>, String> {
    let mut resolved = Vec::with_capacity(secrets.len());
    for (key, secret_ref) in secrets {
        let path = dir.join(secret_ref);
        let value = std::fs::read_to_string(&path).map_err(|e| {
            format!(
                "failed to resolve secret '{secret_ref}' for '{key}' at {}: {e}",
                path.display()
            )
        })?;
        let value = crate::sealed::open(&crate::sealed::secret_name(secret_ref), &value)
            .map_err(|e| format!("failed to resolve secret for '{key}': {e}"))?;
        resolved.push((key.clone(), value.trim_end().to_string()));
    }
    Ok(resolved)
}

#[derive(Debug)]
pub enum DriverError {
    Docker(bollard::errors::Error),
    Io(std::io::Error),
    /// A shelled-out CLI command (`docker compose`, `container`) exited non-zero.
    CommandFailed {
        command: String,
        stderr: String,
    },
    Unavailable(String),
}

impl fmt::Display for DriverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DriverError::Docker(e) => write!(f, "docker engine error: {e}"),
            DriverError::Io(e) => write!(f, "io error: {e}"),
            DriverError::CommandFailed { command, stderr } => {
                write!(f, "`{command}` failed: {stderr}")
            }
            DriverError::Unavailable(msg) => write!(f, "driver unavailable: {msg}"),
        }
    }
}

impl std::error::Error for DriverError {}

impl From<bollard::errors::Error> for DriverError {
    fn from(e: bollard::errors::Error) -> Self {
        DriverError::Docker(e)
    }
}

impl From<std::io::Error> for DriverError {
    fn from(e: std::io::Error) -> Self {
        DriverError::Io(e)
    }
}

/// Drives a single service's container lifecycle. Docker workloads carry an
/// [`AppAddress`] when the gateway reaches them by address; `None` means by
/// name, as when the gateway is not in a container.
pub enum ServiceDriver {
    Container(DockerContainerDriver, Option<Arc<AppAddress>>),
    AppleContainer(AppleContainerDriver),
    Compose(ComposeDriver, Option<Arc<AppAddress>>),
}

impl ServiceDriver {
    /// Refuses, and stops, an installed app that may not run as it is: see
    /// [`sandbox::NetworkRules`] and [`sandbox::reserved_stack_name`]. Every
    /// start does this; it is separate because an image pull comes before the
    /// start, and one that fails must not leave such an app running.
    pub async fn refuse_unsafe(&self) -> Result<(), DriverError> {
        match self {
            ServiceDriver::Container(d, _) => d.allowed_networks().await.map(|_| ()),
            ServiceDriver::AppleContainer(d) => d.refuse_networks().await,
            ServiceDriver::Compose(d, _) => d.refuse_reserved_name().await,
        }
    }

    /// Cold-boots the service if it isn't already running; a no-op if it is
    /// already running (Docker/Compose) or a cheap re-check (apple-container,
    /// which always re-resolves its IP). Returns `Some(host)` only when the
    /// driver dynamically resolved a fresh upstream host (apple-container,
    /// whose containers get a new IP on every start with no stable DNS name)
    /// — the caller caches it in `ServiceRuntimeState`. Docker's address is
    /// not known yet at this point (a container may restart while it boots),
    /// so it is `None` here and [`wait_until_ready`] finds it.
    ///
    /// Forgets the address `runtime` has: a start may bring another.
    pub async fn ensure_started(
        &self,
        runtime: &ServiceRuntimeState,
    ) -> Result<Option<String>, DriverError> {
        runtime.clear_resolved_host();
        match self {
            ServiceDriver::Container(d, _) => d.ensure_started().await.map(|_| None),
            ServiceDriver::AppleContainer(d) => d.ensure_started().await.map(Some),
            ServiceDriver::Compose(d, _) => d.ensure_started().await.map(|_| None),
        }
    }

    /// Cooldown-triggered scale-down. Always a `stop`, never a `down`/`delete`
    /// — a compose-driven stack keeps its containers/networks around so the
    /// next activation is a fast `start`, not a full `up -d` reconciliation
    /// (and likewise for the apple-container driver's `container stop`).
    pub async fn stop(&self) -> Result<(), DriverError> {
        match self {
            ServiceDriver::Container(d, _) => d.stop().await,
            ServiceDriver::AppleContainer(d) => d.stop().await,
            ServiceDriver::Compose(d, _) => d.stop().await,
        }
    }

    fn address(&self) -> Option<&Arc<AppAddress>> {
        match self {
            ServiceDriver::Container(_, address) | ServiceDriver::Compose(_, address) => {
                address.as_ref()
            }
            ServiceDriver::AppleContainer(_) => None,
        }
    }

    /// Whether the service is reached by its configured host name. Not so
    /// for a container with an address: its name is never a fallback.
    fn reached_by_name(&self) -> bool {
        !matches!(self, ServiceDriver::AppleContainer(_)) && self.address().is_none()
    }

    /// Whether `host` is still the address of this app's own container.
    /// Asked right before anything is sent there: Docker gives the address of
    /// a container that died to the next one that starts.
    pub async fn still_at(&self, runtime: &ServiceRuntimeState, host: &str, since: Since) -> Held {
        match self.address() {
            Some(address) => address.holds(runtime.address_memory(), host, since).await,
            None => Held::Yes,
        }
    }
}

/// The host to reach `service` on now, or `None` when its address is not
/// known: it must then be started or looked up first, never called by name.
pub fn current_host(
    driver: Option<&ServiceDriver>,
    runtime: &ServiceRuntimeState,
    service: &ServiceConfig,
) -> Option<String> {
    let by_name = || match driver {
        Some(driver) => driver.reached_by_name(),
        None => sandbox::gateway_container().is_none(),
    };
    runtime
        .resolved_host()
        .or_else(|| by_name().then(|| configured_host(service)).flatten())
}

/// The name in the config: `placement.ip` or `primary_service`. Apple
/// containers have neither.
pub fn configured_host(service: &ServiceConfig) -> Option<String> {
    let placement = &service.placement;
    placement.ip.clone().or(placement.primary_service.clone())
}

/// Waits up to `budget` for a started service to accept connections and
/// returns the host it answers on. An app reached by address is looked up on
/// every attempt, since a container that restarts while it boots comes back
/// with another address, and the address is kept in `runtime` only once the
/// app itself answered there.
pub async fn wait_until_ready(
    driver: Option<&ServiceDriver>,
    runtime: &ServiceRuntimeState,
    service: &ServiceConfig,
    budget: Duration,
) -> Option<String> {
    let port = service.placement.port;
    let Some(address) = driver.and_then(ServiceDriver::address) else {
        let host = current_host(driver, runtime, service)?;
        return super::container::wait_until_ready(&host, port, budget)
            .await
            .then_some(host);
    };
    let deadline = Instant::now() + budget;
    loop {
        let why = match address.look_up().await {
            Ok(Some(host)) => {
                let memory = runtime.address_memory();
                if port_answers(&host, port).await
                    && address.holds(memory, &host, Since::Now).await == Held::Yes
                {
                    runtime.set_resolved_host(host.clone());
                    return Some(host);
                }
                None
            }
            Ok(None) => Some("none of its containers runs on a network it shares".to_string()),
            Err(e) => Some(e.to_string()),
        };
        if Instant::now() >= deadline {
            runtime.clear_resolved_host();
            if let Some(why) = why {
                tracing::error!(app = %address.owner, "no address for the app: {why}");
            }
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// The Docker network bollard-managed single containers are attached to, so
/// they're reachable by name (Docker DNS) from Amoeba's own container.
/// Overridable via `AMOEBA_DOCKER_NETWORK`; defaults to the network name
/// Amoeba's own `docker-compose.yml` already uses.
pub(super) fn docker_network() -> String {
    std::env::var("AMOEBA_DOCKER_NETWORK").unwrap_or_else(|_| "amoeba-net".to_string())
}

/// Builds a driver for every service in the catalog. `docker` is `None` when
/// connecting to the local Docker Engine failed at startup (e.g. no socket
/// present) — container-workload drivers then fail closed with a clear
/// `DriverError::Unavailable` on first use rather than the whole process
/// refusing to start.
pub fn build_all(
    catalog: &ServiceCatalog,
    config_dir: &Path,
    docker: Option<Docker>,
) -> HashMap<String, Arc<ServiceDriver>> {
    let network = docker_network();
    let mut drivers = HashMap::with_capacity(catalog.services.len());

    for (name, svc) in &catalog.services {
        if svc.external.is_some() {
            continue;
        }
        let driver = build_one(name, svc, catalog, config_dir, docker.clone(), &network);
        drivers.insert(name.clone(), Arc::new(driver));
    }

    drivers
}

/// Whether `svc`'s machine lists `"apple-container"` among its `drivers` —
/// the deciding factor for which `container`-workload backend to build.
/// `stack_spec` workloads are unaffected: Apple's `container` CLI has no
/// compose-equivalent today, so those always go through `ComposeDriver`
/// regardless of the machine's drivers.
fn uses_apple_container(svc: &ServiceConfig, catalog: &ServiceCatalog) -> bool {
    svc.machine_name(catalog)
        .and_then(|m| catalog.machines.get(m))
        .is_some_and(|m| m.drivers.iter().any(|d| d == "apple-container"))
}

fn build_one(
    name: &str,
    svc: &ServiceConfig,
    catalog: &ServiceCatalog,
    config_dir: &Path,
    docker: Option<Docker>,
    network: &str,
) -> ServiceDriver {
    if let Some(container) = &svc.container {
        return build_container_driver(name, svc, catalog, container, docker, network, config_dir);
    }

    let stack = svc
        .stack_spec
        .as_ref()
        .expect("validated at load time: exactly one of container/stack_spec is set");

    let project = match stack.mode() {
        StackMode::ComposeFile { project_name, .. } | StackMode::Inline { project_name } => {
            project_name.to_string()
        }
    };
    let address = AppAddress::new(
        docker,
        Owner::Stack {
            project,
            service: svc.upstream_host().to_string(),
        },
        svc.upstream_host(),
        name,
        svc.sandbox.is_some(),
        network,
    );
    let driver = match stack.mode() {
        StackMode::ComposeFile { path, project_name } => {
            let driver = ComposeDriver::for_compose_file(
                path,
                project_name,
                svc.upstream_host(),
                svc.env_from_secret.clone(),
            );
            // Where installs write their stacks; others are the admin's own.
            if Path::new(path).starts_with(config_dir.join("stacks")) {
                driver.installed()
            } else {
                driver
            }
        }
        StackMode::Inline { project_name } => {
            let generated_path = generated_compose_path(config_dir, name);
            ComposeDriver::for_inline(
                generated_path,
                project_name,
                svc.upstream_host(),
                svc.env_from_secret.clone(),
                stack.clone(),
            )
        }
    };
    let driver = match svc.sandbox {
        Some(_) => driver.confined(),
        None => driver,
    };
    // A sandboxed app's compose file was pointed at its own network at install.
    let isolated = svc
        .sandbox
        .as_ref()
        .filter(|_| super::sandbox::gateway_container().is_some());
    let driver = match isolated {
        Some(sandbox) => {
            driver.with_app_network(super::sandbox::network_name(name), sandbox.egress)
        }
        None => driver,
    };
    ServiceDriver::Compose(driver, address)
}

fn build_container_driver(
    name: &str,
    svc: &ServiceConfig,
    catalog: &ServiceCatalog,
    container: &ContainerSpec,
    docker: Option<Docker>,
    network: &str,
    config_dir: &Path,
) -> ServiceDriver {
    let files = super::docker_container::AppFilesMounts {
        app: name.to_string(),
        root: crate::apps::files::files_root(config_dir),
        mounts: svc.files.clone(),
        data: svc.data.clone(),
    };
    // Every app can verify the gateway's signed identity header.
    let mut env = container.env.clone();
    env.extend(super::sandbox::identity_env(name));
    let memory_limit_mb = container
        .resources
        .as_ref()
        .and_then(|r| r.limits.memory)
        .map(|q| q.0);

    if uses_apple_container(svc, catalog) {
        let cpu_cores = container
            .resources
            .as_ref()
            .and_then(|r| r.limits.cpu_cores);
        return ServiceDriver::AppleContainer(
            AppleContainerDriver::new(
                name.to_string(),
                container.image.clone(),
                memory_limit_mb,
                cpu_cores,
                env,
                svc.env_from_secret.clone(),
                container.command.clone(),
                svc.sandbox.clone(),
            )
            .with_network_rules(sandbox::NetworkRules::new(name, catalog))
            .with_files(files),
        );
    }

    let address = AppAddress::new(
        docker.clone(),
        Owner::Container(svc.upstream_host().to_string()),
        svc.upstream_host(),
        svc.upstream_host(),
        svc.sandbox.is_some(),
        network,
    );
    ServiceDriver::Container(
        DockerContainerDriver::new(
            docker,
            svc.upstream_host().to_string(),
            container.image.clone(),
            network.to_string(),
            memory_limit_mb,
            container.runtime.clone(),
            env,
            svc.env_from_secret.clone(),
            container.command.clone(),
            svc.sandbox.clone(),
        )
        .with_network_rules(sandbox::NetworkRules::new(name, catalog))
        .with_files(files),
        address,
    )
}

fn generated_compose_path(config_dir: &Path, service_name: &str) -> PathBuf {
    config_dir
        .join("generated")
        .join(service_name)
        .join("compose.yml")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#Never by name instead]]
    #[tokio::test]
    async fn an_app_without_an_address_is_not_reached_by_its_name() {
        // Something else answers on the name.
        let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = other.local_addr().unwrap().port();
        let service: ServiceConfig = serde_json::from_value(json!({
            "placement": { "type": "vm", "primary_service": "localhost", "port": port },
            "stack_spec": { "compose_file": "/unused.yaml", "project_name": "crm" },
            "permissions": {}
        }))
        .unwrap();
        let driver = |address| {
            ServiceDriver::Compose(
                ComposeDriver::for_compose_file("/unused.yaml", "crm", "localhost", HashMap::new()),
                address,
            )
        };
        let by_address = driver(Some(AppAddress::without_docker("crm", "localhost")));
        let runtime = ServiceRuntimeState::new();
        let wait = Duration::from_millis(300);

        assert_eq!(current_host(Some(&by_address), &runtime, &service), None);
        runtime.set_resolved_host("127.0.0.1".into());
        assert_eq!(
            wait_until_ready(Some(&by_address), &runtime, &service, wait).await,
            None
        );
        assert_eq!(runtime.resolved_host(), None, "the old address is dropped");
        runtime.set_resolved_host("127.0.0.1".into());
        assert!(by_address.ensure_started(&runtime).await.is_err());
        assert_eq!(runtime.resolved_host(), None, "a start forgets it too");
        let now = Since::Now;
        let held = by_address.still_at(&runtime, "127.0.0.1", now).await;
        assert_eq!(held, Held::Unknown, "Docker is silent");

        // A gateway outside a container still uses the name.
        let by_name = driver(None);
        let host = Some("localhost".to_string());
        assert_eq!(current_host(Some(&by_name), &runtime, &service), host);
        assert_eq!(
            wait_until_ready(Some(&by_name), &runtime, &service, wait).await,
            host
        );
        let held = by_name.still_at(&runtime, "localhost", now).await;
        assert_eq!(held, Held::Yes);
    }

    #[test]
    fn proxy_secret_is_read_from_the_secrets_directory() {
        let dir = std::env::temp_dir().join(format!(
            "amoeba-proxy-secret-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let secret_dir = dir.join("pdf");
        std::fs::create_dir_all(&secret_dir).unwrap();
        std::fs::write(secret_dir.join("API_KEY"), "s3cret\n").unwrap();

        let resolved = resolve_secret_map(
            &dir,
            &HashMap::from([("API_KEY".into(), "pdf/API_KEY".into())]),
        )
        .unwrap();
        assert_eq!(resolved, vec![("API_KEY".into(), "s3cret".into())]);
        std::fs::remove_dir_all(&dir).ok();
    }
}
