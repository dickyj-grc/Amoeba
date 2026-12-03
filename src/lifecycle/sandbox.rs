//! What the container drivers share to confine an app (see
//! [`crate::config::schema::Sandbox`]): its own network, the user to run as,
//! the writable scratch paths on a read-only root, and the identity settings
//! every app container gets.

use crate::auth::identity;
use std::collections::HashMap;
use std::process::Stdio;
use tokio::process::Command;

/// Who a root image runs as when it may not run as root: `nobody`.
pub const NON_ROOT_USER: &str = "65534:65534";
/// Writable scratch space on a read-only root filesystem.
pub const SCRATCH_PATHS: [&str; 3] = ["/tmp", "/run", "/var/tmp"];
/// Hard memory limit for a sandboxed app that declares none.
pub const DEFAULT_MEMORY_MB: u64 = 1024;

/// The gateway's own container, which joins each app's network to reach it:
/// `AMOEBA_SELF_CONTAINER`, else the hostname Docker gives it. `None` when
/// the gateway does not run in a container, as in native mode on a Mac.
pub fn gateway_container() -> Option<String> {
    std::env::var("AMOEBA_SELF_CONTAINER")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::path::Path::new("/.dockerenv")
                .exists()
                .then(|| std::env::var("HOSTNAME").ok())
                .flatten()
        })
}

/// Whether a container named after app `app` was made by Amoeba: it carries
/// the spec label, or sits on a network Amoeba gives its apps (containers
/// from before the label). Amoeba never removes or replaces a container
/// that fails this, such as one a person made by hand with the same name.
pub fn made_by_amoeba<'a>(
    app: &str,
    has_spec_label: bool,
    mut networks: impl Iterator<Item = &'a str>,
) -> bool {
    let own = network_name(app);
    has_spec_label || networks.any(|n| n == own || n == "amoeba-net" || n == EGRESS_NETWORK)
}

/// The refusal for a container Amoeba did not make.
pub fn foreign_container_message(name: &str) -> String {
    format!(
        "a Docker container named '{name}' already exists and was not made by Amoeba; remove or rename it, or install the app under another name"
    )
}

/// Where Docker finds the gateway's app files root (`<config dir>/files`).
/// The gateway may itself run in a container, where its own paths mean
/// nothing to the Docker host, so the root is found through its mounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilesSource {
    /// In a named volume (`amoeba-data`); `prefix` is the root's path inside
    /// it. Mounted with a volume subpath, which needs Docker 26 (API 1.45).
    Volume { name: String, prefix: String },
    /// A folder on the Docker host: a bind-mounted config dir, or the
    /// gateway's own path when it runs natively.
    Bind { root: std::path::PathBuf },
}

impl FilesSource {
    /// The Docker mount of one app folder (`<app>/<id>` under the root).
    pub fn mount(&self, folder: &str, target: &str, read_only: bool) -> bollard::models::Mount {
        use bollard::models::{Mount, MountTypeEnum, MountVolumeOptions};
        match self {
            FilesSource::Volume { name, prefix } => Mount {
                target: Some(target.to_string()),
                source: Some(name.clone()),
                typ: Some(MountTypeEnum::VOLUME),
                read_only: Some(read_only),
                volume_options: Some(MountVolumeOptions {
                    no_copy: Some(true),
                    subpath: Some(
                        [prefix.as_str(), folder]
                            .into_iter()
                            .filter(|p| !p.is_empty())
                            .collect::<Vec<_>>()
                            .join("/"),
                    ),
                    ..Default::default()
                }),
                ..Default::default()
            },
            FilesSource::Bind { root } => Mount {
                target: Some(target.to_string()),
                source: Some(root.join(folder).to_string_lossy().into_owned()),
                typ: Some(MountTypeEnum::BIND),
                read_only: Some(read_only),
                ..Default::default()
            },
        }
    }
}

/// The source of `files_root` given the gateway container's mounts: the
/// mount whose destination holds it, deepest first. `None` when no mount
/// does, so files written there would vanish with the container.
pub fn files_source_from_mounts(
    files_root: &std::path::Path,
    mounts: &[bollard::models::MountPoint],
) -> Option<FilesSource> {
    use bollard::models::MountPointTypeEnum;
    mounts
        .iter()
        .filter_map(|m| {
            let dest = std::path::Path::new(m.destination.as_deref()?);
            let rel = files_root.strip_prefix(dest).ok()?;
            Some((dest.components().count(), m, rel.to_path_buf()))
        })
        .max_by_key(|(depth, _, _)| *depth)
        .and_then(|(_, m, rel)| match m.typ {
            Some(MountPointTypeEnum::VOLUME) => Some(FilesSource::Volume {
                name: m.name.clone()?,
                prefix: rel.to_string_lossy().into_owned(),
            }),
            Some(MountPointTypeEnum::BIND) => Some(FilesSource::Bind {
                root: std::path::Path::new(m.source.as_deref()?).join(rel),
            }),
            _ => None,
        })
}

/// Resolves (once per process) where Docker finds the files root, and checks
/// that a volume subpath is supported.
pub async fn files_source(
    docker: &bollard::Docker,
    files_root: &std::path::Path,
) -> Result<FilesSource, String> {
    // Once per root (files, data, cache) for the life of the process.
    static SOURCES: std::sync::OnceLock<
        std::sync::Mutex<HashMap<std::path::PathBuf, FilesSource>>,
    > = std::sync::OnceLock::new();
    let sources = SOURCES.get_or_init(Default::default);
    if let Some(source) = sources
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(files_root)
    {
        return Ok(source.clone());
    }
    let source = match gateway_container() {
        None => FilesSource::Bind {
            root: std::path::absolute(files_root).map_err(|e| e.to_string())?,
        },
        Some(gateway) => {
            let inspect = docker
                .inspect_container(
                    &gateway,
                    None::<bollard::container::InspectContainerOptions>,
                )
                .await
                .map_err(|e| format!("could not inspect the gateway container '{gateway}': {e}"))?;
            files_source_from_mounts(files_root, inspect.mounts.as_deref().unwrap_or_default())
                .ok_or_else(|| {
                    format!(
                        "app files need {} on a volume or bind mount of the gateway container",
                        files_root.display()
                    )
                })?
        }
    };
    if matches!(source, FilesSource::Volume { .. }) {
        let version = docker
            .version()
            .await
            .map_err(|e| format!("could not read the Docker version: {e}"))?;
        let api = version.api_version.unwrap_or_default();
        if !api_at_least(&api, 1, 45) {
            return Err(format!(
                "app files on a Docker volume need Docker 26 or newer (API 1.45); this host runs Docker {} (API {api})",
                version.version.unwrap_or_default()
            ));
        }
    }
    sources
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(files_root.to_path_buf(), source.clone());
    Ok(source)
}

/// Whether a Docker API version (`1.45`) is at least `major.minor`.
pub fn api_at_least(version: &str, major: u32, minor: u32) -> bool {
    let mut parts = version.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let found = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    found >= (major, minor)
}

/// A compose file with its `amoeba-net` network (the external network apps
/// join to be reached by the gateway) pointed at `network` instead, so the
/// stack shares a network with the gateway only. Unchanged when the file has
/// no such network.
pub fn isolate_compose_network(
    compose: &str,
    network: &str,
    egress: bool,
) -> Result<String, String> {
    let mut doc: serde_yaml::Value =
        serde_yaml::from_str(compose).map_err(|e| format!("invalid compose file: {e}"))?;
    let Some(networks) = doc.get_mut("networks").and_then(|n| n.as_mapping_mut()) else {
        return Ok(compose.to_string());
    };
    let mut changed = false;
    let mut gateway_key = None;
    for (key, value) in networks.iter_mut() {
        let Some(spec) = value.as_mapping_mut() else {
            continue;
        };
        let external = spec
            .get("external")
            .and_then(|e| e.as_bool())
            .unwrap_or(false);
        let name = spec
            .get("name")
            .and_then(|n| n.as_str())
            .or(key.as_str())
            .unwrap_or_default();
        if external && name == "amoeba-net" {
            spec.insert("name".into(), network.into());
            changed = true;
            gateway_key = key.as_str().map(str::to_string);
        }
    }
    if !changed {
        return Ok(compose.to_string());
    }
    if egress && let Some(gateway_key) = gateway_key {
        networks.insert(
            EGRESS_NETWORK.into(),
            serde_yaml::from_str(&format!("{{external: true, name: {EGRESS_NETWORK}}}"))
                .expect("static yaml"),
        );
        // Services on the gateway network also get the egress network.
        let services = doc
            .get_mut("services")
            .and_then(|s| s.as_mapping_mut())
            .into_iter()
            .flat_map(|m| m.values_mut());
        for service in services {
            let Some(nets) = service.get_mut("networks") else {
                continue;
            };
            if let Some(list) = nets.as_sequence_mut() {
                if list
                    .iter()
                    .any(|n| n.as_str() == Some(gateway_key.as_str()))
                {
                    // First, so Compose uses it as the default route.
                    list.insert(0, EGRESS_NETWORK.into());
                }
            } else if let Some(map) = nets.as_mapping_mut()
                && map.contains_key(gateway_key.as_str())
            {
                map.insert(EGRESS_NETWORK.into(), serde_yaml::Value::Null);
            }
        }
    }
    serde_yaml::to_string(&doc).map_err(|e| format!("cannot write the compose file: {e}"))
}

/// Where sandboxed apps with `egress` get outbound access. The gateway never
/// joins it (so it can never become the gateway's route), and its bridge has
/// inter-container traffic off, so apps on it cannot reach each other.
pub const EGRESS_NETWORK: &str = "amoeba-egress";
/// Docker bridge option that stops containers on one network talking.
pub const NO_ICC_OPTION: (&str, &str) = ("com.docker.network.bridge.enable_icc", "false");

/// The network only this app and the gateway share. Always internal.
pub fn network_name(service: &str) -> String {
    format!("amoeba-app-{service}")
}

/// The network a container is created on, which Docker uses as its default
/// route. An app that may call out is created on [`EGRESS_NETWORK`] first;
/// its private network is attached afterwards, so the gateway can still
/// reach it and the internet stays the default route.
pub fn primary_network(app_network: Option<&str>, shared: &str, egress: bool) -> String {
    match (app_network, egress) {
        (Some(_), true) => EGRESS_NETWORK.to_string(),
        (Some(app), false) => app.to_string(),
        (None, _) => shared.to_string(),
    }
}

/// Settings every app container gets: the gateway's public key, to verify
/// `x-amoeba-identity`, and the app's own service name, its expected `aud`.
pub fn identity_env(service: &str) -> HashMap<String, String> {
    HashMap::from([
        (identity::PUBLIC_KEY_ENV.to_string(), identity::public_key()),
        (identity::SERVICE_NAME_ENV.to_string(), service.to_string()),
    ])
}

/// Whether an image's configured user (`Config.User`) is root: unset,
/// `root` or uid 0, with or without a group.
pub fn is_root_user(user: &str) -> bool {
    let name = user.split(':').next().unwrap_or("").trim();
    name.is_empty() || name == "root" || name == "0"
}

/// An image's runtime config, from `docker image inspect` or, for Apple
/// containers, `container image inspect`. `None` when it cannot be read.
pub async fn image_config(image: &str, apple: bool) -> Option<serde_json::Value> {
    let program = if apple { "container" } else { "docker" };
    let output = Command::new(program)
        .args(["image", "inspect", image])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let first = json.get(0).unwrap_or(&json);
    // Docker: `[{"Config": {...}}]`. Apple: `[{"variants": [{"config": {"config": {...}}}]}]`.
    first
        .get("Config")
        .or_else(|| {
            first
                .get("variants")
                .and_then(|v| v.get(0))
                .and_then(|v| v.get("config"))
                .and_then(|c| c.get("config"))
        })
        .cloned()
}

/// The user to run `image` as: `None` keeps the image's own user, which is
/// what happens when root is allowed or the image already names a non-root
/// user. An image that cannot be inspected runs as [`NON_ROOT_USER`].
pub async fn run_as_user(image: &str, apple: bool, run_as_root: bool) -> Option<String> {
    if run_as_root {
        return None;
    }
    let user = image_config(image, apple)
        .await
        .and_then(|c| c.get("User").and_then(|u| u.as_str()).map(str::to_string))
        .unwrap_or_default();
    is_root_user(&user).then(|| NON_ROOT_USER.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_root_is_found_through_the_gateways_mounts() {
        use bollard::models::{MountPoint, MountPointTypeEnum};
        let root = std::path::Path::new("/etc/amoeba/files");
        let volume = MountPoint {
            typ: Some(MountPointTypeEnum::VOLUME),
            name: Some("amoeba_amoeba-data".into()),
            destination: Some("/etc/amoeba".into()),
            ..Default::default()
        };
        let source = files_source_from_mounts(root, std::slice::from_ref(&volume)).unwrap();
        assert_eq!(
            source,
            FilesSource::Volume {
                name: "amoeba_amoeba-data".into(),
                prefix: "files".into()
            }
        );
        let mount = source.mount("web/scripts", "/scripts", true);
        assert_eq!(
            mount.volume_options.unwrap().subpath.as_deref(),
            Some("files/web/scripts")
        );
        assert_eq!(mount.read_only, Some(true));

        // A bind mount of the config dir; the deepest mount wins.
        let bind = MountPoint {
            typ: Some(MountPointTypeEnum::BIND),
            source: Some("/srv/amoeba/config".into()),
            destination: Some("/etc/amoeba".into()),
            ..Default::default()
        };
        let socket = MountPoint {
            typ: Some(MountPointTypeEnum::BIND),
            source: Some("/var/run/docker.sock".into()),
            destination: Some("/var/run/docker.sock".into()),
            ..Default::default()
        };
        let source = files_source_from_mounts(root, &[socket.clone(), bind]).unwrap();
        assert_eq!(
            source
                .mount("web/scripts", "/scripts", true)
                .source
                .as_deref(),
            Some("/srv/amoeba/config/files/web/scripts")
        );
        assert_eq!(files_source_from_mounts(root, &[socket]), None);
    }

    // @lat: [[gateway#Sandbox#Only its own containers]]
    #[test]
    fn only_containers_amoeba_made_count_as_its_own() {
        assert!(made_by_amoeba("web", true, std::iter::empty()));
        // From before the spec label: on an Amoeba network.
        assert!(made_by_amoeba("web", false, ["amoeba-net"].into_iter()));
        assert!(made_by_amoeba("web", false, ["amoeba-app-web"].into_iter()));
        // Made by hand, on the default bridge or none.
        assert!(!made_by_amoeba("web", false, ["bridge"].into_iter()));
        assert!(!made_by_amoeba("web", false, std::iter::empty()));
        // Another app's network does not make it this app's.
        assert!(!made_by_amoeba("web", false, ["amoeba-app-db"].into_iter()));
    }

    #[test]
    fn docker_api_versions_compare_numerically() {
        assert!(api_at_least("1.45", 1, 45));
        assert!(api_at_least("1.56", 1, 45));
        assert!(!api_at_least("1.44", 1, 45));
        assert!(!api_at_least("", 1, 45));
    }

    #[test]
    fn egress_is_the_default_route() {
        assert_eq!(
            primary_network(Some("amoeba-app-web"), "amoeba-net", true),
            EGRESS_NETWORK
        );
        assert_eq!(
            primary_network(Some("amoeba-app-web"), "amoeba-net", false),
            "amoeba-app-web"
        );
        assert_eq!(primary_network(None, "amoeba-net", true), "amoeba-net");
    }

    // @lat: [[gateway#Gateway is the only way in#Compose apps get their own network]]
    #[test]
    fn compose_apps_are_moved_off_the_shared_network() {
        let compose = "services:\n  web:\n    image: x\n    networks: [amoeba-net]\nnetworks:\n  amoeba-net:\n    external: true\n";
        let isolated = isolate_compose_network(compose, "amoeba-app-web", false).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&isolated).unwrap();
        assert_eq!(doc["networks"]["amoeba-net"]["name"], "amoeba-app-web");
        assert_eq!(doc["networks"]["amoeba-net"]["external"], true);
        assert_eq!(doc["services"]["web"]["networks"][0], "amoeba-net");

        // A stack's own networks are left alone.
        let own = "services: {}\nnetworks:\n  backend: {}\n";
        assert_eq!(
            isolate_compose_network(own, "amoeba-app-web", false).unwrap(),
            own
        );

        // With egress, services also join the shared egress network.
        let online = isolate_compose_network(compose, "amoeba-app-web", true).unwrap();
        let doc: serde_yaml::Value = serde_yaml::from_str(&online).unwrap();
        assert_eq!(doc["networks"][EGRESS_NETWORK]["name"], EGRESS_NETWORK);
        assert_eq!(doc["services"]["web"]["networks"][0], EGRESS_NETWORK);
        assert_eq!(doc["services"]["web"]["networks"][1], "amoeba-net");
    }

    #[test]
    fn recognizes_root_users() {
        for root in ["", "root", "0", "0:0", "root:root", " 0 "] {
            assert!(is_root_user(root), "{root:?}");
        }
        for other in ["lightpanda", "1000", "1000:1000", "node", "65534:65534"] {
            assert!(!is_root_user(other), "{other:?}");
        }
    }
}
