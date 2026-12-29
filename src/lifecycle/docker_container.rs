//! Scenario 1 driver: Amoeba owns a single container's full lifecycle
//! directly via the Docker Engine API (`bollard`), rather than shelling out
//! to compose. Named `docker_container` (not `container`) to avoid confusion
//! with `lifecycle::container`, which is unrelated runtime-activity
//! bookkeeping (cooldown/connection tracking) — no Docker calls there.

use super::driver::{DriverError, SPEC_LABEL, resolve_env_from_secret, spec_fingerprint};
use super::sandbox::{
    self, DEFAULT_MEMORY_MB, EGRESS_NETWORK, FilesSource, Moment, NO_ICC_OPTION, NetworkError,
    NetworkRules, SCRATCH_PATHS, gateway_container,
};
use super::subnet;
use crate::config::schema::{DataMount, FileMount, Sandbox};
use bollard::Docker;
use bollard::container::{
    Config, CreateContainerOptions, InspectContainerOptions, RemoveContainerOptions,
    StartContainerOptions, StopContainerOptions,
};
use bollard::errors::Error as BollardError;
use bollard::models::{HostConfig, Ipam, IpamConfig};
use bollard::network::{
    ConnectNetworkOptions, CreateNetworkOptions, DisconnectNetworkOptions, InspectNetworkOptions,
    ListNetworksOptions,
};
use std::collections::HashMap;

/// The IPv4 ranges Docker's networks hold now.
async fn used_subnets(docker: &Docker) -> Result<Vec<subnet::Ipv4Net>, DriverError> {
    let networks = docker
        .list_networks(None::<ListNetworksOptions<String>>)
        .await?;
    Ok(subnet::parse_used(
        networks
            .iter()
            .filter_map(|n| n.ipam.as_ref()?.config.as_ref())
            .flatten()
            .filter_map(|c| c.subnet.as_deref()),
    ))
}

pub struct DockerContainerDriver {
    /// `None` when connecting to the local Docker Engine failed at startup
    /// (e.g. no socket present) — every call then fails closed instead of the
    /// whole process refusing to start over an unreachable daemon.
    docker: Option<Docker>,
    /// Also the container's name: it must equal `placement.ip` so Docker DNS
    /// resolves it from Amoeba's own container on the shared network.
    container_name: String,
    image: String,
    network: String,
    memory_limit_bytes: Option<i64>,
    /// OCI runtime name (`runsc`, `kata-runtime`, …). `None` leaves the daemon default.
    runtime: Option<String>,
    /// Non-sensitive environment variables set at container creation time.
    env: HashMap<String, String>,
    env_from_secret: HashMap<String, String>,
    /// Replaces the image's `CMD` when non-empty.
    command: Vec<String>,
    /// Confinement and a network of its own; `None` runs it as before
    /// sandboxing, on the shared `network`.
    sandbox: Option<Sandbox>,
    /// App files mounted read-only. See [`Self::with_files`].
    files: AppFilesMounts,
    network_rules: NetworkRules,
}

/// An app's `files` folders and where they live on the gateway.
#[derive(Debug, Clone, Default)]
pub struct AppFilesMounts {
    /// The app's name: its folders are `<root>/<app>/<id>`.
    pub app: String,
    /// `<config dir>/files`, as the gateway sees it.
    pub root: std::path::PathBuf,
    /// Read-only `files` folders.
    pub mounts: Vec<FileMount>,
    /// Writable `data` folders, under `<config dir>/data` or `cache`.
    pub data: Vec<DataMount>,
}

impl AppFilesMounts {
    pub fn is_empty(&self) -> bool {
        self.mounts.is_empty() && self.data.is_empty()
    }

    /// `<config dir>/data` or `<config dir>/cache`, for one data folder.
    pub fn data_root(&self, mount: &DataMount) -> std::path::PathBuf {
        self.root
            .parent()
            .unwrap_or(&self.root)
            .join(mount.root_name())
    }

    /// Creates every folder, so a mount never points at a missing path.
    pub fn ensure_dirs(&self) -> Result<(), DriverError> {
        for mount in &self.mounts {
            crate::apps::files::ensure_dir(
                &self.root,
                &crate::apps::files::mount_dir(&self.root, &self.app, mount),
            )?;
        }
        for mount in &self.data {
            let root = self.data_root(mount);
            crate::apps::files::ensure_data_dir(&root, &root.join(&self.app).join(mount.id()))?;
        }
        Ok(())
    }

    /// The roots the mounts come from: files, and each data root used.
    pub fn roots(&self) -> Vec<std::path::PathBuf> {
        let mut roots = Vec::new();
        if !self.mounts.is_empty() {
            roots.push(self.root.clone());
        }
        for mount in &self.data {
            let root = self.data_root(mount);
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        roots
    }

    /// Docker mounts: `files` read-only, `data` writable. `source_of` says
    /// where Docker finds each root.
    pub fn docker_mounts(
        &self,
        source_of: impl Fn(&std::path::Path) -> Option<FilesSource>,
    ) -> Vec<bollard::models::Mount> {
        let mut out = Vec::new();
        if let Some(source) = source_of(&self.root) {
            for m in &self.mounts {
                out.push(source.mount(&self.folder(m), &m.mount, true));
            }
        }
        for m in &self.data {
            if let Some(source) = source_of(&self.data_root(m)) {
                out.push(source.mount(&format!("{}/{}", self.app, m.id()), &m.mount, false));
            }
        }
        out
    }

    /// A folder's path under the root: `<app>/<id>`.
    pub fn folder(&self, mount: &FileMount) -> String {
        format!("{}/{}", self.app, mount.id())
    }
}

impl DockerContainerDriver {
    #[allow(clippy::too_many_arguments)] // one per container setting
    pub fn new(
        docker: Option<Docker>,
        container_name: String,
        image: String,
        network: String,
        memory_limit_mb: Option<u64>,
        runtime: Option<String>,
        env: HashMap<String, String>,
        env_from_secret: HashMap<String, String>,
        command: Vec<String>,
        sandbox: Option<Sandbox>,
    ) -> Self {
        Self {
            docker,
            container_name,
            image,
            network,
            memory_limit_bytes: memory_limit_mb.map(|mb| (mb * 1024 * 1024) as i64),
            runtime,
            env,
            env_from_secret,
            command,
            sandbox,
            files: AppFilesMounts::default(),
            network_rules: NetworkRules::default(),
        }
    }

    /// Decides which of `sandbox.networks` the app may join.
    pub fn with_network_rules(mut self, rules: NetworkRules) -> Self {
        self.network_rules = rules;
        self
    }

    /// The networks of `sandbox.networks` to connect the container to. An app
    /// that may not join one of them is stopped: it can be running since
    /// before the rule, and would stay on the network.
    pub async fn allowed_networks(&self) -> Result<Vec<String>, DriverError> {
        let asked = match &self.sandbox {
            Some(sandbox) if !sandbox.networks.is_empty() => &sandbox.networks,
            _ => return Ok(Vec::new()),
        };
        match self
            .network_rules
            .check(
                &self.container_name,
                asked,
                Some(self.docker()?),
                Moment::Start,
            )
            .await
        {
            Ok(networks) => Ok(networks),
            Err(NetworkError::Unknown(e)) => Err(e.into()),
            Err(NetworkError::Refused(why)) => {
                let why = match self.stop().await {
                    Ok(()) => why,
                    Err(e) => format!("{why}. Stopping the app failed: {e}"),
                };
                tracing::error!(app = %self.container_name, "app refused and stopped: {why}");
                Err(DriverError::Unavailable(why))
            }
        }
    }

    /// Mounts the app's `files` folders read-only into the container.
    pub fn with_files(mut self, files: AppFilesMounts) -> Self {
        self.files = files;
        self
    }

    /// The app's own network, when it is sandboxed and the gateway can join
    /// it; otherwise the shared one, as before.
    fn app_network(&self) -> Option<String> {
        self.sandbox.as_ref()?;
        if gateway_container().is_none() {
            tracing::warn!(
                app = %self.container_name,
                "the gateway is not in a container, so it cannot join a network of the app's own; using the shared network"
            );
            return None;
        }
        Some(sandbox::network_name(&self.container_name))
    }

    /// Where the container is created. Docker keeps that network as the
    /// default route, so an app with egress is created on [`EGRESS_NETWORK`]
    /// and joined to its private network afterwards.
    fn primary_network(&self) -> String {
        sandbox::primary_network(
            self.app_network().as_deref(),
            &self.network,
            self.sandbox.as_ref().is_some_and(|s| s.egress),
        )
    }

    /// Creates the app's network, internal so it reaches nothing but the
    /// gateway, and attaches the gateway to it. An app with egress also joins
    /// [`EGRESS_NETWORK`] once created; the gateway never does, so no app
    /// network can become the gateway's default route.
    async fn prepare_network(&self) -> Result<(), DriverError> {
        let Some(name) = self.app_network() else {
            return Ok(());
        };
        let docker = self.docker()?;
        let internal = true;
        if self.sandbox.as_ref().is_some_and(|s| s.egress) {
            self.ensure_egress_network().await?;
        }
        let gateway = gateway_container().expect("app_network checked it");
        match docker
            .inspect_network(&name, None::<InspectNetworkOptions<String>>)
            .await
        {
            Ok(network) if network.internal == Some(internal) => {}
            Ok(_) => {
                // Egress changed: the internal flag cannot be changed in place.
                let _ = docker
                    .disconnect_network(
                        &name,
                        DisconnectNetworkOptions {
                            container: gateway.clone(),
                            force: true,
                        },
                    )
                    .await;
                docker.remove_network(&name).await?;
                self.create_network(&name, internal).await?;
            }
            Err(BollardError::DockerResponseServerError {
                status_code: 404, ..
            }) => self.create_network(&name, internal).await?,
            Err(e) => return Err(e.into()),
        }
        match docker
            .connect_network(
                &name,
                ConnectNetworkOptions {
                    container: gateway,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(()) => Ok(()),
            // Already attached.
            Err(BollardError::DockerResponseServerError {
                status_code: 403 | 409,
                ..
            }) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    async fn ensure_egress_network(&self) -> Result<(), DriverError> {
        let docker = self.docker()?;
        match docker
            .inspect_network(EGRESS_NETWORK, None::<InspectNetworkOptions<String>>)
            .await
        {
            Ok(_) => Ok(()),
            Err(BollardError::DockerResponseServerError {
                status_code: 404, ..
            }) => {
                let created = docker
                    .create_network(CreateNetworkOptions {
                        name: EGRESS_NETWORK.to_string(),
                        driver: "bridge".to_string(),
                        options: HashMap::from([(
                            NO_ICC_OPTION.0.to_string(),
                            NO_ICC_OPTION.1.to_string(),
                        )]),
                        ..Default::default()
                    })
                    .await;
                match created {
                    // Another app created it first.
                    Ok(_)
                    | Err(BollardError::DockerResponseServerError {
                        status_code: 409, ..
                    }) => Ok(()),
                    Err(e) => Err(e.into()),
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Creates the app's network on a small range of its own
    /// ([`subnet::create_with_free_subnet`]), not one from Docker's pools.
    async fn create_network(&self, name: &str, internal: bool) -> Result<(), DriverError> {
        let docker = self.docker()?;
        subnet::create_with_free_subnet(
            subnet::CONTAINER_PREFIX,
            || used_subnets(docker),
            |block| async move {
                docker
                    .create_network(CreateNetworkOptions {
                        name: name.to_string(),
                        driver: "bridge".to_string(),
                        internal,
                        ipam: Ipam {
                            config: block.map(|b| {
                                vec![IpamConfig {
                                    subnet: Some(b.to_string()),
                                    ..Default::default()
                                }]
                            }),
                            ..Default::default()
                        },
                        labels: HashMap::from([(
                            sandbox::APP_LABEL.to_string(),
                            self.container_name.clone(),
                        )]),
                        ..Default::default()
                    })
                    .await?;
                Ok(())
            },
        )
        .await
    }

    fn docker(&self) -> Result<&Docker, DriverError> {
        self.docker.as_ref().ok_or_else(|| {
            DriverError::Unavailable("no connection to the local Docker Engine".to_string())
        })
    }

    pub async fn ensure_started(&self) -> Result<(), DriverError> {
        let docker = self.docker()?;
        let networks = self.allowed_networks().await?;
        let config = self.config().await?;
        let spec = config
            .labels
            .as_ref()
            .and_then(|l| l.get(SPEC_LABEL))
            .cloned();

        match docker
            .inspect_container(&self.container_name, None::<InspectContainerOptions>)
            .await
        {
            Ok(inspect) => {
                let found = inspect
                    .config
                    .as_ref()
                    .and_then(|c| c.labels.as_ref())
                    .and_then(|l| l.get(SPEC_LABEL));
                // Someone else's container with this name: leave it alone.
                let joined = inspect
                    .network_settings
                    .as_ref()
                    .and_then(|n| n.networks.as_ref());
                if !sandbox::made_by_amoeba(
                    &self.container_name,
                    found.is_some(),
                    joined
                        .into_iter()
                        .flat_map(|n| n.keys().map(String::as_str)),
                ) {
                    return Err(DriverError::Unavailable(
                        sandbox::foreign_container_message(&self.container_name),
                    ));
                }
                if found != spec.as_ref() {
                    // Made from an older spec (or before specs were labelled):
                    // starting it would run the old image, command or env.
                    docker
                        .remove_container(
                            &self.container_name,
                            // `v`: also the image's anonymous volumes, which
                            // a new container would not reuse anyway.
                            Some(RemoveContainerOptions {
                                force: true,
                                v: true,
                                ..Default::default()
                            }),
                        )
                        .await?;
                    self.prepare_network().await?;
                    return self.create_and_start(config, networks).await;
                }
                // A rebuilt gateway is a new container and has left this
                // app's network. Reattach before the readiness probe, or a
                // container that is already listening looks stopped.
                self.prepare_network().await?;
                let running = inspect
                    .state
                    .as_ref()
                    .and_then(|s| s.running)
                    .unwrap_or(false);
                if running {
                    return Ok(());
                }
                docker
                    .start_container(&self.container_name, None::<StartContainerOptions<String>>)
                    .await?;
                Ok(())
            }
            Err(BollardError::DockerResponseServerError {
                status_code: 404, ..
            }) => {
                self.prepare_network().await?;
                self.create_and_start(config, networks).await
            }
            Err(e) => Err(e.into()),
        }
    }

    /// The container to create: [`Self::config_for_user`] with the user a
    /// sandboxed root image runs as.
    async fn config(&self) -> Result<Config<String>, DriverError> {
        let user = match &self.sandbox {
            Some(sandbox) => sandbox::run_as_user(&self.image, false, sandbox.run_as_root).await,
            None => None,
        };
        let mut mounts = Vec::new();
        if !self.files.is_empty() {
            self.files.ensure_dirs()?;
            let mut sources = HashMap::new();
            for root in self.files.roots() {
                let source = sandbox::files_source(self.docker()?, &root)
                    .await
                    .map_err(DriverError::Unavailable)?;
                sources.insert(root, source);
            }
            mounts = self.files.docker_mounts(|root| sources.get(root).cloned());
        }
        self.config_for_user(user, mounts)
    }

    /// The container to create, labelled with a fingerprint of its settings
    /// so a changed spec is detected later.
    fn config_for_user(
        &self,
        user: Option<String>,
        mounts: Vec<bollard::models::Mount>,
    ) -> Result<Config<String>, DriverError> {
        let mut env = self.env.clone();
        env.extend(resolve_env_from_secret(&self.env_from_secret)?);
        // Sorted, so the same env always gives the same fingerprint.
        let mut env: Vec<String> = env.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
        env.sort();

        let network = self.primary_network();
        let memory_limit = self.memory_limit_bytes.or(self
            .sandbox
            .as_ref()
            .map(|_| (DEFAULT_MEMORY_MB * 1024 * 1024) as i64));
        let memory = memory_limit.map(|b| b.to_string());
        let sandbox_spec = self
            .sandbox
            .as_ref()
            .map(|s| serde_json::to_string(s).unwrap_or_default())
            .unwrap_or_default();
        let mount_spec: Vec<String> = mounts
            .iter()
            .map(|m| serde_json::to_string(m).unwrap_or_default())
            .collect();
        let fingerprint = spec_fingerprint(
            [
                self.image.as_str(),
                network.as_str(),
                sandbox_spec.as_str(),
                user.as_deref().unwrap_or(""),
                memory.as_deref().unwrap_or(""),
                self.runtime.as_deref().unwrap_or(""),
                "env",
            ]
            .into_iter()
            .chain(env.iter().map(String::as_str))
            .chain(["command"])
            .chain(self.command.iter().map(String::as_str))
            // Nothing for apps without files, so their fingerprint is unchanged.
            .chain(mount_spec.iter().map(String::as_str)),
        );

        let mut host_config = HostConfig {
            memory: memory_limit,
            network_mode: Some(network),
            runtime: self.runtime.clone(),
            mounts: (!mounts.is_empty()).then_some(mounts),
            ..Default::default()
        };
        if let Some(sandbox) = &self.sandbox {
            host_config.cap_drop = Some(vec!["ALL".to_string()]);
            if !sandbox.capabilities.is_empty() {
                host_config.cap_add = Some(sandbox.capabilities.clone());
            }
            host_config.security_opt = Some(vec!["no-new-privileges:true".to_string()]);
            host_config.pids_limit = Some(i64::from(sandbox.pids_limit));
            if sandbox.read_only_root {
                host_config.readonly_rootfs = Some(true);
                // `mode=1777` like /tmp: otherwise Docker gives the tmpfs the
                // image directory's mode (root 755 for /run), and an app
                // running as 65534 cannot write its pid file there.
                host_config.tmpfs = Some(
                    SCRATCH_PATHS
                        .iter()
                        .map(|p| (p.to_string(), "rw,nosuid,size=64m,mode=1777".to_string()))
                        .collect(),
                );
            }
        }
        Ok(Config {
            image: Some(self.image.clone()),
            env: if env.is_empty() { None } else { Some(env) },
            cmd: (!self.command.is_empty()).then(|| self.command.clone()),
            user,
            labels: Some(HashMap::from([(SPEC_LABEL.to_string(), fingerprint)])),
            host_config: Some(host_config),
            ..Default::default()
        })
    }

    /// `networks`: from [`Self::allowed_networks`].
    async fn create_and_start(
        &self,
        config: Config<String>,
        networks: Vec<String>,
    ) -> Result<(), DriverError> {
        let docker = self.docker()?;
        let options = CreateContainerOptions {
            name: self.container_name.clone(),
            platform: None,
        };

        docker.create_container(Some(options), config).await?;
        // The private network (when egress took the default route) and any
        // extra networks the app may use, such as one holding its database.
        let primary = self.primary_network();
        let mut extra = Vec::new();
        if let Some(app) = self.app_network()
            && app != primary
        {
            extra.push(app);
        }
        if self.sandbox.as_ref().is_some_and(|s| s.egress) && primary != EGRESS_NETWORK {
            extra.push(EGRESS_NETWORK.to_string());
        }
        extra.extend(networks);
        for network in &extra {
            docker
                .connect_network(
                    network,
                    ConnectNetworkOptions {
                        container: self.container_name.clone(),
                        ..Default::default()
                    },
                )
                .await?;
        }
        docker
            .start_container(&self.container_name, None::<StartContainerOptions<String>>)
            .await?;
        Ok(())
    }

    pub async fn stop(&self) -> Result<(), DriverError> {
        let docker = self.docker()?;
        // Never stop a container someone else made with this name.
        if let Ok(inspect) = docker
            .inspect_container(&self.container_name, None::<InspectContainerOptions>)
            .await
        {
            let labelled = inspect
                .config
                .as_ref()
                .and_then(|c| c.labels.as_ref())
                .is_some_and(|l| l.contains_key(SPEC_LABEL));
            let networks = inspect
                .network_settings
                .as_ref()
                .and_then(|n| n.networks.as_ref());
            if !sandbox::made_by_amoeba(
                &self.container_name,
                labelled,
                networks
                    .into_iter()
                    .flat_map(|n| n.keys().map(String::as_str)),
            ) {
                tracing::warn!(
                    app = %self.container_name,
                    "{}; not stopping it",
                    sandbox::foreign_container_message(&self.container_name)
                );
                return Ok(());
            }
        }

        match docker
            .stop_container(&self.container_name, Some(StopContainerOptions { t: 10 }))
            .await
        {
            Ok(()) => Ok(()),
            // Already stopped (304) or never created (404): nothing to do.
            Err(BollardError::DockerResponseServerError {
                status_code: 304, ..
            }) => Ok(()),
            Err(BollardError::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(command: &[&str], env: &[(&str, &str)]) -> String {
        let driver = DockerContainerDriver::new(
            None,
            "lightpanda".into(),
            "lightpanda/browser:latest".into(),
            "amoeba-net".into(),
            Some(1024),
            None,
            env.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            HashMap::new(),
            command.iter().map(|c| c.to_string()).collect(),
            None,
        );
        driver
            .config_for_user(None, Vec::new())
            .unwrap()
            .labels
            .unwrap()[SPEC_LABEL]
            .clone()
    }

    // @lat: [[gateway#Sandbox#What the container gets]]
    #[test]
    fn a_sandboxed_container_is_confined() {
        let driver = DockerContainerDriver::new(
            None,
            "scraper".into(),
            "img".into(),
            "amoeba-net".into(),
            None,
            None,
            HashMap::new(),
            HashMap::new(),
            Vec::new(),
            Some(Sandbox {
                capabilities: vec!["NET_BIND_SERVICE".into()],
                ..Default::default()
            }),
        );
        let config = driver
            .config_for_user(Some(sandbox::NON_ROOT_USER.into()), Vec::new())
            .unwrap();
        let host = config.host_config.unwrap();
        assert_eq!(host.cap_drop.unwrap(), ["ALL"]);
        assert_eq!(host.cap_add.unwrap(), ["NET_BIND_SERVICE"]);
        assert_eq!(host.security_opt.unwrap(), ["no-new-privileges:true"]);
        assert_eq!(host.readonly_rootfs, Some(true));
        let tmpfs = host.tmpfs.unwrap();
        // Every scratch path is writable by the app's non-root user.
        for path in SCRATCH_PATHS {
            assert!(tmpfs[path].contains("mode=1777"), "{path}");
        }
        assert_eq!(host.pids_limit, Some(256));
        assert_eq!(host.memory, Some((DEFAULT_MEMORY_MB * 1024 * 1024) as i64));
        assert_eq!(config.user.as_deref(), Some(sandbox::NON_ROOT_USER));

        // Unsandboxed services (written by hand, or installed before) are untouched.
        let plain = DockerContainerDriver::new(
            None,
            "old".into(),
            "img".into(),
            "amoeba-net".into(),
            None,
            None,
            HashMap::new(),
            HashMap::new(),
            Vec::new(),
            None,
        );
        let host = plain
            .config_for_user(None, Vec::new())
            .unwrap()
            .host_config
            .unwrap();
        assert!(host.cap_drop.is_none() && host.readonly_rootfs.is_none() && host.memory.is_none());
        assert_eq!(host.network_mode.as_deref(), Some("amoeba-net"));
    }

    // @lat: [[deploy#App files#Mounted read-only]]
    #[test]
    fn files_are_read_only_data_is_writable_and_both_change_the_spec() {
        let driver = || {
            DockerContainerDriver::new(
                None,
                "web".into(),
                "img".into(),
                "amoeba-net".into(),
                None,
                None,
                HashMap::new(),
                HashMap::new(),
                Vec::new(),
                Some(Sandbox::default()),
            )
        };
        let files = AppFilesMounts {
            app: "web".into(),
            root: "/etc/amoeba/files".into(),
            mounts: vec![FileMount {
                mount: "/scripts".into(),
                description: String::new(),
                max_bytes: None,
            }],
            data: vec![DataMount {
                mount: "/root/.ollama".into(),
                description: String::new(),
                backup: false,
            }],
        };
        // The gateway keeps /etc/amoeba in the `amoeba-data` volume.
        let volume = bollard::models::MountPoint {
            typ: Some(bollard::models::MountPointTypeEnum::VOLUME),
            name: Some("amoeba-data".into()),
            destination: Some("/etc/amoeba".into()),
            ..Default::default()
        };
        let source_of = |root: &std::path::Path| {
            sandbox::files_source_from_mounts(root, std::slice::from_ref(&volume))
        };
        let with = driver().with_files(files.clone());
        let config = with
            .config_for_user(None, files.docker_mounts(source_of))
            .unwrap();
        let mounts = config.host_config.clone().unwrap().mounts.unwrap();
        assert_eq!(mounts.len(), 2);
        assert_eq!(mounts[0].target.as_deref(), Some("/scripts"));
        assert_eq!(mounts[0].read_only, Some(true));
        let subpath = |m: &bollard::models::Mount| {
            m.volume_options.as_ref().unwrap().subpath.clone().unwrap()
        };
        assert_eq!(subpath(&mounts[0]), "files/web/scripts");
        // A data folder is writable and, with backup off, lives under cache/.
        assert_eq!(mounts[1].target.as_deref(), Some("/root/.ollama"));
        assert_eq!(mounts[1].read_only, Some(false));
        assert_eq!(subpath(&mounts[1]), "cache/web/root-.ollama");
        // Adding files recreates the container; no files keeps old labels.
        let plain = driver().config_for_user(None, Vec::new()).unwrap();
        assert!(plain.host_config.unwrap().mounts.is_none());
        assert_ne!(
            config.labels.unwrap()[SPEC_LABEL],
            plain.labels.unwrap()[SPEC_LABEL]
        );
    }

    #[test]
    fn spec_label_changes_with_the_spec_only() {
        let env = [("A", "1"), ("B", "2"), ("C", "3"), ("D", "4")];
        let mcp = label(&["mcp"], &env);
        for _ in 0..8 {
            assert_eq!(label(&["mcp"], &env), mcp);
        }
        assert_ne!(label(&["serve"], &env), mcp);
        assert_ne!(label(&["mcp"], &[("A", "9")]), mcp);
        assert_ne!(label(&[], &env), mcp);
    }
}
