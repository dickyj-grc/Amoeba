//! What the container drivers share to confine an app (see
//! [`crate::config::schema::Sandbox`]): its own network, the user to run as,
//! the writable scratch paths on a read-only root, and the identity settings
//! every app container gets.

use crate::auth::identity;
use crate::config::schema::ServiceCatalog;
use bollard::Docker;
use bollard::container::InspectContainerOptions;
use bollard::models::ContainerInspectResponse;
use bollard::network::InspectNetworkOptions;
use serde_json::Value as Json;
use std::collections::{BTreeSet, HashMap};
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

/// The container that has an app's name.
#[derive(Debug)]
pub enum Named {
    /// There is none.
    None,
    /// Amoeba made it for the app.
    App(Box<ContainerInspectResponse>),
    /// It is not the app's, with the refusal: Amoeba never stops, removes or
    /// replaces it.
    Other(String),
}

/// Looks up the container named after `app`.
pub async fn find_container(docker: &Docker, app: &str) -> Result<Named, bollard::errors::Error> {
    match docker
        .inspect_container(app, None::<InspectContainerOptions>)
        .await
    {
        Ok(found) => Ok(judge_container(app, found, gateway_container().as_deref())),
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(Named::None),
        Err(e) => Err(e),
    }
}

/// An app's container carries the spec label, or, from before the label, sits
/// on a network Amoeba gives its apps. The gateway's own is on one of those
/// too, and so are the others of Amoeba's Compose files.
fn judge_container(app: &str, found: ContainerInspectResponse, gateway: Option<&str>) -> Named {
    let name = found.name.as_deref().map(|n| n.trim_start_matches('/'));
    // Docker also takes the start of an id for a name: `cafe` finds any
    // container whose id starts so.
    if name.is_some_and(|n| n != app) {
        return Named::None;
    }
    let hostname = found.config.as_ref().and_then(|c| c.hostname.as_deref());
    let id = found.id.as_deref().unwrap_or_default();
    if gateway.is_some_and(|g| name == Some(g) || hostname == Some(g) || id.starts_with(g)) {
        return Named::Other(format!(
            "the Docker container '{app}' is the Amoeba gateway itself; install the app under \
             another name"
        ));
    }
    let labels = found.config.as_ref().and_then(|c| c.labels.as_ref());
    let has = |label: &str| labels.is_some_and(|l| l.contains_key(label));
    if has(super::driver::SPEC_LABEL) {
        return Named::App(Box::new(found));
    }
    if has(COMPOSE_PROJECT_LABEL) {
        return Named::Other(format!(
            "a Docker container named '{app}' already exists and was made by Docker Compose, \
             not for this app; install the app under another name"
        ));
    }
    let own = network_name(app);
    let networks = found
        .network_settings
        .as_ref()
        .and_then(|n| n.networks.as_ref());
    if networks.is_some_and(|n| {
        n.keys()
            .any(|n| *n == own || n == GATEWAY_NETWORK || n == EGRESS_NETWORK)
    }) {
        return Named::App(Box::new(found));
    }
    Named::Other(format!(
        "a Docker container named '{app}' already exists and was not made by Amoeba; remove or \
         rename it, or install the app under another name"
    ))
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

/// The network every app was on before each got its own; a compose file still
/// names it to say which services the gateway reaches.
const GATEWAY_NETWORK: &str = "amoeba-net";

/// Service settings a compose app may use as it likes: they stay inside its
/// own containers. Anything else is checked one by one or refused, so a
/// setting Compose adds later is refused until someone has looked at it.
const COMPOSE_SERVICE_KEYS: &[&str] = &[
    "attach",
    "cap_drop",
    "command",
    "configs",
    "container_name",
    "cpu_count",
    "cpu_percent",
    "cpu_period",
    "cpu_quota",
    "cpu_shares",
    "cpus",
    "cpuset",
    "depends_on",
    "dns",
    "dns_opt",
    "dns_search",
    "domainname",
    "entrypoint",
    "expose",
    "extra_hosts",
    "group_add",
    "healthcheck",
    "hostname",
    "image",
    "init",
    "labels",
    "links",
    "mac_address",
    "mem_limit",
    "mem_reservation",
    "mem_swappiness",
    "memswap_limit",
    "pids_limit",
    "platform",
    "ports",
    "profiles",
    "pull_policy",
    "read_only",
    "restart",
    "scale",
    "shm_size",
    "stdin_open",
    "stop_grace_period",
    "stop_signal",
    "sysctls",
    "tmpfs",
    "tty",
    "ulimits",
    "umask",
    "user",
    "working_dir",
];

/// What Docker gives every container anyway, so adding it back after
/// `cap_drop: [ALL]` grants nothing new.
const DEFAULT_CAPABILITIES: &[&str] = &[
    "AUDIT_WRITE",
    "CHOWN",
    "DAC_OVERRIDE",
    "FOWNER",
    "FSETID",
    "KILL",
    "MKNOD",
    "NET_BIND_SERVICE",
    "NET_RAW",
    "SETFCAP",
    "SETGID",
    "SETPCAP",
    "SETUID",
    "SYS_CHROOT",
];

/// The gateway variables `docker compose` needs to find Docker, sign in to a
/// private registry (its config is under `DOCKER_CONFIG` or `HOME`) and get
/// through a proxy. A sandboxed app's compose file sees no other variable of
/// the gateway, whose environment holds its signing key.
const DOCKER_CLI_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "XDG_RUNTIME_DIR",
    "DOCKER_HOST",
    "DOCKER_CONFIG",
    "DOCKER_CONTEXT",
    "DOCKER_CERT_PATH",
    "DOCKER_TLS",
    "DOCKER_TLS_VERIFY",
    "DOCKER_API_VERSION",
    "DOCKER_DEFAULT_PLATFORM",
    "SSH_AUTH_SOCK",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "all_proxy",
];

/// Of the gateway's variables, those `docker compose` needs.
fn docker_cli_env(
    vars: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    vars.filter(|(name, _)| name.to_str().is_some_and(|n| DOCKER_CLI_ENV.contains(&n)))
        .collect()
}

/// Runs a sandboxed app's `docker compose` without the gateway's own
/// variables. Call it after setting the app's, so the app's cannot replace
/// the ones Docker needs.
pub fn confine_compose_env(cmd: &mut Command, app_env: HashMap<String, String>) {
    cmd.env_clear()
        .envs(app_env)
        .envs(docker_cli_env(std::env::vars_os()));
}

/// Whether a setting or secret of this name would change how `docker compose`
/// itself runs (where Docker is, which files it reads) instead of the app.
pub fn steers_docker_compose(name: &str) -> bool {
    DOCKER_CLI_ENV.contains(&name)
        || ["BUILDKIT_", "BUILDX_", "COMPOSE_", "DOCKER_", "LD_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// The gateway variable `text` would read through `$NAME` or `${NAME}`: a
/// proxy address may hold a password. `PATH` and `HOME` hold nothing. With
/// `escapes`, `$$` is a plain dollar, as in a compose file.
pub fn gateway_variable(text: &str, escapes: bool) -> Option<&'static str> {
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        rest = &rest[at + 1..];
        if escapes && let Some(after) = rest.strip_prefix('$') {
            rest = after;
            continue;
        }
        let name = rest.trim_start_matches(['{', '(']);
        let end = name
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(name.len());
        if let Some(found) = private_gateway_variable(&name[..end]) {
            return Some(found);
        }
    }
    None
}

fn private_gateway_variable(name: &str) -> Option<&'static str> {
    DOCKER_CLI_ENV
        .iter()
        .copied()
        .find(|known| *known == name && !matches!(*known, "PATH" | "HOME"))
}

/// Reads an app's compose file and refuses what would reach the host, the
/// gateway or another app. Errors name the service and the setting, never the
/// value, which may be a secret.
///
/// The result is what must be written and run ([`compose_text`]), never the
/// original text: Docker's YAML reader may see duplicate keys, tags or merges
/// differently.
pub fn check_compose(text: &str, app: &str) -> Result<Json, String> {
    let doc = compose_doc(text)?;
    let top = doc
        .as_object()
        .ok_or("invalid compose file: it must be a mapping with services")?;
    for key in top.keys() {
        let fix = match key.as_str() {
            "configs" | "name" | "networks" | "services" | "version" | "volumes" => continue,
            k if k.starts_with("x-") => continue,
            "include" => "copy its services into this file",
            "secrets" => {
                "declare the secret in schema.secrets and pass it to the service with environment"
            }
            _ => "remove it",
        };
        return Err(format!("compose file: {key} is not allowed; {fix}"));
    }
    if let Some(refusal) = reserved_stack_name(app, None) {
        return Err(refusal);
    }
    for (name, spec) in section(&doc, "volumes")?.into_iter().flatten() {
        check_compose_volume(name, spec)?;
    }
    for (name, spec) in section(&doc, "networks")?.into_iter().flatten() {
        check_compose_network(name, spec)?;
    }
    for (name, spec) in section(&doc, "configs")?.into_iter().flatten() {
        if let Some(key) = other_key(spec, &["content", "labels"])? {
            return Err(format!(
                "compose config '{name}': {key} is not allowed; write the text under content"
            ));
        }
    }
    let services = section(&doc, "services")?.ok_or("compose file: it has no services")?;
    for (name, service) in services {
        check_compose_service(service, &doc)
            .map_err(|problem| format!("compose service '{name}': {problem}"))?;
    }
    super::names::Reserved::new(None).check_compose(&doc)?;
    if let Some(name) = find_gateway_variable(&doc) {
        return Err(format!(
            "compose file: ${name} is not allowed, it is a variable of the gateway; declare a \
             setting of your own in schema.env (or write $${name} for the container's shell)"
        ));
    }
    Ok(doc)
}

/// A compose file as JSON, with its merges applied.
pub fn compose_doc(text: &str) -> Result<Json, String> {
    let mut yaml: serde_yaml::Value =
        serde_yaml::from_str(text).map_err(|e| format!("invalid compose file: {e}"))?;
    // One pass leaves a merge that came in through another merge.
    for _ in 0..16 {
        yaml.apply_merge()
            .map_err(|e| format!("invalid compose file: {e}"))?;
        if !has_merge(&yaml) {
            break;
        }
    }
    plain_json(yaml)
}

/// The checked compose file as text. JSON is YAML too, with every string
/// quoted and no tags or anchors, so it reads the same to every parser.
pub fn compose_text(doc: &Json) -> String {
    let mut text = serde_json::to_string_pretty(doc).expect("JSON values always serialise");
    // YAML counts these as line breaks or refuses them unescaped. In JSON
    // they can only be inside a string.
    for c in ['\u{7f}', '\u{85}', '\u{2028}', '\u{2029}', '\u{feff}'] {
        text = text.replace(c, &format!("\\u{:04x}", c as u32));
    }
    text + "\n"
}

fn has_merge(value: &serde_yaml::Value) -> bool {
    match value {
        serde_yaml::Value::Mapping(map) => map.contains_key("<<") || map.values().any(has_merge),
        serde_yaml::Value::Sequence(list) => list.iter().any(has_merge),
        serde_yaml::Value::Tagged(tagged) => has_merge(&tagged.value),
        _ => false,
    }
}

/// YAML as JSON, refusing what JSON cannot say exactly.
fn plain_json(value: serde_yaml::Value) -> Result<Json, String> {
    use serde_yaml::Value as Yaml;
    Ok(match value {
        Yaml::Null => Json::Null,
        Yaml::Bool(b) => b.into(),
        Yaml::String(s) => s.into(),
        Yaml::Number(n) => match serde_json::to_value(&n) {
            Ok(number @ Json::Number(_)) => number,
            _ => {
                return Err("compose file: .inf and .nan are not allowed; write a number".into());
            }
        },
        Yaml::Sequence(list) => list.into_iter().map(plain_json).collect::<Result<_, _>>()?,
        Yaml::Mapping(map) => {
            let mut object = serde_json::Map::new();
            for (key, value) in map {
                match key {
                    Yaml::String(key) if key != "<<" => object.insert(key, plain_json(value)?),
                    Yaml::String(_) => {
                        return Err(
                            "compose file: << nests too deep; write the settings out".into()
                        );
                    }
                    _ => {
                        return Err("compose file: a key is not text; put quotes around it".into());
                    }
                };
            }
            Json::Object(object)
        }
        Yaml::Tagged(tagged) => {
            return Err(format!(
                "compose file: the tag {} is not allowed; write the plain value",
                tagged.tag
            ));
        }
    })
}

/// A top-level mapping; `None` when absent or empty (`volumes:`).
fn section<'a>(
    doc: &'a Json,
    key: &str,
) -> Result<Option<&'a serde_json::Map<String, Json>>, String> {
    match doc.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Object(map)) => Ok(Some(map)),
        Some(_) => Err(format!("compose file: {key} must be a mapping")),
    }
}

/// The first key of `spec` not in `allowed`. An empty value has none.
fn other_key<'a>(spec: &'a Json, allowed: &[&str]) -> Result<Option<&'a str>, String> {
    match spec {
        Json::Null => Ok(None),
        Json::Object(map) => Ok(map
            .keys()
            .map(String::as_str)
            .find(|k| !allowed.contains(k) && !k.starts_with("x-"))),
        _ => Err("compose file: a setting that must be a mapping is not one".into()),
    }
}

/// `external`, `name` and driver options can turn a named volume into a host
/// folder, the gateway's state or another app's data.
fn check_compose_volume(name: &str, spec: &Json) -> Result<(), String> {
    let refused = match other_key(spec, &["driver", "external", "labels"])? {
        Some(key) => key,
        None if !matches!(spec.get("driver"), None | Some(Json::Null))
            && spec["driver"] != "local" =>
        {
            "driver"
        }
        None if !matches!(spec.get("external"), None | Some(Json::Bool(false))) => "external",
        None => return Ok(()),
    };
    Err(format!(
        "compose volume '{name}': {refused} is not allowed; declare a plain named volume \
         ({name}: {{}})"
    ))
}

/// The name Docker would know a network without a project prefix by.
fn is_gateway_network(key: &str, spec: &Json) -> bool {
    match spec.get("name") {
        None => key == GATEWAY_NETWORK,
        Some(name) => name == GATEWAY_NETWORK,
    }
}

fn check_compose_network(name: &str, spec: &Json) -> Result<(), String> {
    let gateway = is_gateway_network(name, spec);
    let allowed = [
        "attachable",
        "driver",
        "enable_ipv4",
        "enable_ipv6",
        "external",
        "internal",
        "labels",
    ];
    let refused = match other_key(spec, &allowed)? {
        Some("name") if gateway => None,
        other => other,
    }
    .or_else(|| {
        let bridge =
            matches!(spec.get("driver"), None | Some(Json::Null)) || spec["driver"] == "bridge";
        (!bridge).then_some("driver")
    })
    .or_else(|| {
        let external = match spec.get("external") {
            None | Some(Json::Bool(false)) => false,
            Some(Json::Bool(true)) => !gateway,
            Some(_) => true,
        };
        external.then_some("external")
    });
    match refused {
        Some(key) => Err(format!(
            "compose network '{name}': {key} is not allowed; use {GATEWAY_NETWORK} \
             (external: true) to be reached by the gateway, or a plain network of the app's own"
        )),
        None => Ok(()),
    }
}

fn check_compose_service(service: &Json, doc: &Json) -> Result<(), String> {
    let settings = service
        .as_object()
        .ok_or("it must be a mapping of settings")?;
    for (key, value) in settings {
        match key.as_str() {
            "privileged" if *value == false => {}
            "privileged" => return Err("privileged is not allowed; remove it".into()),
            "cap_add" => {
                let known = value.as_array().is_some_and(|caps| {
                    caps.iter().all(|cap| {
                        let cap = cap.as_str().unwrap_or_default().to_ascii_uppercase();
                        DEFAULT_CAPABILITIES.contains(&cap.strip_prefix("CAP_").unwrap_or(&cap))
                    })
                });
                if !known {
                    return Err(format!(
                        "cap_add is not allowed beyond Docker's default capabilities; keep only \
                         {}",
                        DEFAULT_CAPABILITIES.join(", ")
                    ));
                }
            }
            "network_mode" | "pid" | "ipc" => {
                let value = value.as_str().unwrap_or_default();
                // Another service of this file is checked like this one.
                let sibling = value
                    .strip_prefix("service:")
                    .is_some_and(|other| doc["services"].get(other).is_some());
                let own = match key.as_str() {
                    "network_mode" => value == "none",
                    "ipc" => matches!(value, "none" | "private" | "shareable"),
                    _ => false,
                };
                if !sibling && !own {
                    return Err(format!(
                        "{key} is not allowed to leave the app's own containers; remove it, or \
                         use service:<name> for another service of this file"
                    ));
                }
            }
            "security_opt" => {
                let safe = value.as_array().is_some_and(|options| {
                    options.iter().all(|o| {
                        matches!(
                            o.as_str(),
                            Some(
                                "no-new-privileges"
                                    | "no-new-privileges:true"
                                    | "no-new-privileges=true"
                            )
                        )
                    })
                });
                if !safe {
                    return Err(
                        "security_opt is not allowed to weaken the container; keep only \
                         no-new-privileges:true"
                            .into(),
                    );
                }
            }
            "volumes" => {
                let entries = value.as_array().ok_or("volumes must be a list")?;
                for (i, entry) in entries.iter().enumerate() {
                    if !is_own_volume(entry, doc) {
                        return Err(format!(
                            "volumes entry {} is not allowed; mount only named volumes declared \
                             under the top-level volumes (data:/path), not host paths, the Docker \
                             socket or variables",
                            i + 1
                        ));
                    }
                }
            }
            "networks" => check_service_networks(value, doc)?,
            "environment" => check_environment(value)?,
            "logging" => {
                let driver = value.get("driver").unwrap_or(&Json::Null);
                let local = matches!(driver.as_str(), Some("json-file" | "local" | "none"));
                if other_key(value, &["driver", "options"])?.is_some()
                    || !(driver.is_null() || local)
                {
                    return Err(
                        "logging is not allowed to send logs elsewhere; use the driver \
                                json-file, local or none"
                            .into(),
                    );
                }
            }
            "deploy" => check_deploy(value)?,
            k if COMPOSE_SERVICE_KEYS.contains(&k) || k.starts_with("x-") => {}
            _ => {
                let fix = match key.as_str() {
                    "build" => "build the image first and name it in image",
                    "env_file" => "list the variables under environment",
                    "label_file" => "list the labels under labels",
                    "extends" => "write the settings in this service",
                    "secrets" => "declare it in schema.secrets and pass it with environment",
                    "volumes_from" => "mount a named volume in both services",
                    "devices" | "gpus" | "device_cgroup_rules" => {
                        "remove it, compose apps get no host devices"
                    }
                    "post_start" | "pre_start" | "pre_stop" => {
                        "run it from the image's own command"
                    }
                    _ => "remove it",
                };
                return Err(format!("{key} is not allowed; {fix}"));
            }
        }
    }
    Ok(())
}

/// Whether a service's volume entry is an anonymous volume, a tmpfs or a named
/// volume the file declares; everything else is, or may become, a host path.
fn is_own_volume(entry: &Json, doc: &Json) -> bool {
    // One letter before a colon is a Windows drive to Compose.
    let declared =
        |name: &str| name.len() > 1 && !name.contains('$') && doc["volumes"].get(name).is_some();
    let target = |path: &str| path.starts_with('/') && !path.contains('$');
    match entry {
        Json::String(spec) => {
            let parts: Vec<&str> = spec.split(':').collect();
            match parts[..] {
                [path] => target(path),
                [name, path] => declared(name) && target(path),
                [name, path, options] => {
                    declared(name)
                        && target(path)
                        && options
                            .split(',')
                            .all(|o| matches!(o, "ro" | "rw" | "z" | "Z" | "nocopy"))
                }
                _ => false,
            }
        }
        Json::Object(map) => {
            let source_ok = match (map.get("type").and_then(Json::as_str), map.get("source")) {
                (Some("volume" | "tmpfs"), None) => true,
                (Some("volume"), Some(source)) => source.as_str().is_some_and(declared),
                _ => false,
            };
            let known = ["type", "source", "target", "read_only", "volume", "tmpfs"];
            source_ok
                && map.keys().all(|k| known.contains(&k.as_str()))
                && map.get("target").and_then(Json::as_str).is_some_and(target)
        }
        _ => false,
    }
}

fn check_service_networks(value: &Json, doc: &Json) -> Result<(), String> {
    let names: Vec<&str> = match value {
        Json::Null => vec![],
        Json::Array(list) => list
            .iter()
            .map(|n| n.as_str().ok_or("networks must be a list of names"))
            .collect::<Result<_, _>>()?,
        Json::Object(map) => {
            let allowed = [
                "aliases",
                "gw_priority",
                "ipv4_address",
                "ipv6_address",
                "mac_address",
                "priority",
            ];
            for (name, spec) in map {
                if let Some(key) = other_key(spec, &allowed)? {
                    return Err(format!("networks.{name}.{key} is not allowed; remove it"));
                }
            }
            map.keys().map(String::as_str).collect()
        }
        _ => return Err("networks must be a list of names".into()),
    };
    match names
        .iter()
        .find(|n| **n != "default" && doc["networks"].get(**n).is_none())
    {
        Some(_) => Err(
            "networks names a network this file does not declare; add it under the \
                        top-level networks"
                .into(),
        ),
        None => Ok(()),
    }
}

/// A variable listed without a value is copied from the environment of
/// `docker compose`, so its name must be plain and not one of the gateway's.
fn check_environment(value: &Json) -> Result<(), String> {
    let names: Vec<&str> = match value {
        Json::Array(list) => list
            .iter()
            .map(|item| item.as_str().ok_or("environment must list NAME=value"))
            .collect::<Result<_, _>>()?,
        Json::Object(map) => map
            .iter()
            .filter(|(_, v)| v.is_null())
            .map(|(k, _)| k.as_str())
            .collect(),
        Json::Null => vec![],
        _ => return Err("environment must be a list or a mapping".into()),
    };
    for item in names {
        let name = item.split('=').next().unwrap_or_default();
        if name.contains('$') {
            return Err(
                "environment is not allowed to take a variable's name from another variable; \
                 write the name"
                    .into(),
            );
        }
        if !item.contains('=')
            && let Some(name) = private_gateway_variable(name)
        {
            return Err(format!(
                "environment is not allowed to copy {name} from the gateway; give it a value, \
                 e.g. {name}=${{APP_{name}}} with APP_{name} in schema.env"
            ));
        }
    }
    Ok(())
}

fn check_deploy(value: &Json) -> Result<(), String> {
    let allowed = [
        "endpoint_mode",
        "labels",
        "mode",
        "placement",
        "replicas",
        "resources",
        "restart_policy",
        "rollback_config",
        "update_config",
    ];
    let refused = |key: &str| format!("deploy: {key} is not allowed; remove it");
    if let Some(key) = other_key(value, &allowed)? {
        return Err(refused(key));
    }
    let resources = value.get("resources").unwrap_or(&Json::Null);
    if let Some(key) = other_key(resources, &["limits", "reservations"])? {
        return Err(refused(key));
    }
    for part in ["limits", "reservations"] {
        let limits = resources.get(part).unwrap_or(&Json::Null);
        if let Some(key) = other_key(limits, &["cpus", "memory", "pids"])? {
            return Err(refused(key));
        }
    }
    Ok(())
}

fn find_gateway_variable(value: &Json) -> Option<&'static str> {
    match value {
        Json::String(text) => gateway_variable(text, true),
        Json::Array(list) => list.iter().find_map(find_gateway_variable),
        Json::Object(map) => map.values().find_map(find_gateway_variable),
        _ => None,
    }
}

/// The names Docker gives a stack's own volumes and networks,
/// `<project>_<key>`. Two apps can arrive at the same one (`a` with `b_c`,
/// `a_b` with `c`) and would then share it.
pub fn stack_resource_names(doc: &Json, app: &str) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::from([format!("network {app}_default")]);
    for (kind, section) in [("volume", "volumes"), ("network", "networks")] {
        for (key, spec) in doc[section].as_object().into_iter().flatten() {
            if spec.get("external") != Some(&Json::Bool(true)) {
                names.insert(format!("{kind} {app}_{key}"));
            }
        }
    }
    names
}

/// Puts a checked compose file on `network`, which only the app and the
/// gateway share: its `amoeba-net` becomes that network, and `primary` (the
/// service the gateway calls) and every service with no networks of its own
/// join it. With `egress` those also join the egress network; without it, the
/// stack's own networks are made internal, or they would be a way out.
pub fn isolate_compose_network(doc: &mut Json, network: &str, primary: &str, egress: bool) {
    let Some(top) = doc.as_object_mut() else {
        return;
    };
    let mut networks = match top.remove("networks") {
        Some(Json::Object(map)) => map,
        _ => Default::default(),
    };
    let external = |name: &str| serde_json::json!({"external": true, "name": name});
    let mut gateway_keys: Vec<String> = networks
        .iter()
        .filter(|(key, spec)| is_gateway_network(key, spec))
        .map(|(key, _)| key.clone())
        .collect();
    if gateway_keys.is_empty() {
        gateway_keys.push(GATEWAY_NETWORK.to_string());
    }
    for key in &gateway_keys {
        networks.insert(key.clone(), external(network));
    }
    if egress {
        networks.insert(EGRESS_NETWORK.into(), external(EGRESS_NETWORK));
    }

    if let Some(services) = top.get_mut("services").and_then(Json::as_object_mut) {
        // A primary service that is not in the file: reach them all.
        let all = !services.contains_key(primary);
        for (name, service) in services.iter_mut() {
            let Some(service) = service.as_object_mut() else {
                continue;
            };
            if service.contains_key("network_mode") {
                continue;
            }
            let nets = service.entry("networks").or_insert(Json::Null);
            let empty = match nets {
                Json::Array(list) => list.is_empty(),
                Json::Object(map) => map.is_empty(),
                _ => true,
            };
            if empty {
                *nets = Json::Array(vec![]);
            }
            match nets {
                Json::Array(list) => {
                    if list.iter().any(|n| n == "default") {
                        networks.entry("default").or_insert(Json::Null);
                    }
                    let joined = list
                        .iter()
                        .any(|n| gateway_keys.iter().any(|key| n == key.as_str()));
                    if !joined && (empty || all || name == primary) {
                        list.push(gateway_keys[0].as_str().into());
                    } else if !joined {
                        continue;
                    }
                    if egress {
                        // First, so Compose uses it as the default route.
                        list.insert(0, EGRESS_NETWORK.into());
                    }
                }
                Json::Object(map) => {
                    if map.contains_key("default") {
                        networks.entry("default").or_insert(Json::Null);
                    }
                    let joined = gateway_keys.iter().any(|key| map.contains_key(key));
                    if !joined && (all || name == primary) {
                        map.insert(gateway_keys[0].clone(), Json::Null);
                    } else if !joined {
                        continue;
                    }
                    if egress {
                        map.insert(EGRESS_NETWORK.into(), Json::Null);
                    }
                }
                _ => unreachable!("made a list above"),
            }
        }
    }

    if !egress {
        for spec in networks.values_mut() {
            if spec.get("external") == Some(&Json::Bool(true)) {
                continue;
            }
            if !spec.is_object() {
                *spec = serde_json::json!({});
            }
            spec["internal"] = true.into();
        }
    }
    top.insert("networks".into(), Json::Object(networks));
}

/// Where sandboxed apps with `egress` get outbound access. The gateway never
/// joins it (so it can never become the gateway's route), and its bridge has
/// inter-container traffic off, so apps on it cannot reach each other.
pub const EGRESS_NETWORK: &str = "amoeba-egress";
/// Docker bridge option that stops containers on one network talking.
pub const NO_ICC_OPTION: (&str, &str) = ("com.docker.network.bridge.enable_icc", "false");

const APP_NETWORK_PREFIX: &str = "amoeba-app-";

/// The network only this app and the gateway share. Always internal.
pub fn network_name(service: &str) -> String {
    format!("{APP_NETWORK_PREFIX}{service}")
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

/// The Docker networks apps may join through `sandbox.networks`, as a comma
/// separated list of names. Only an admin can set the gateway's environment.
pub const APP_NETWORKS_ENV: &str = "AMOEBA_APP_NETWORKS";

/// What becomes of an app that was installed on a network no admin has
/// registered, typically its database's: `false` keeps it running with a
/// warning at every start, `true` stops it. New installs always need the
/// registration, and [`NetworkRules`] refuses Amoeba's networks either way.
const STOP_APPS_ON_UNREGISTERED_NETWORKS: bool = false;

/// When [`NetworkRules`] are asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Moment {
    Install,
    /// The app is installed already, perhaps before there were rules.
    Start,
}

/// Why an app does not get its networks.
#[derive(Debug)]
pub enum NetworkError {
    /// It may not join one of them; a running container must be stopped.
    Refused(String),
    /// Docker did not say enough to decide.
    Unknown(bollard::errors::Error),
}

/// Which networks an app may join besides its own. A network of Amoeba or of
/// another app is refused even when an admin registered it: the gateway
/// reaches its Docker proxy and every app over those, by name, and any
/// container on them can answer to that name.
#[derive(Debug, Clone, Default)]
pub struct NetworkRules {
    /// The admin's list.
    pub registered: BTreeSet<String>,
    /// The network of apps without one of their own.
    pub shared: String,
    /// The gateway's container.
    pub gateway: Option<String>,
    /// Compose projects of the other services.
    pub stacks: BTreeSet<String>,
}

impl NetworkRules {
    /// The rules for `app` on this gateway.
    pub fn new(app: &str, catalog: &ServiceCatalog) -> Self {
        let registered = std::env::var(APP_NETWORKS_ENV).unwrap_or_default();
        NetworkRules {
            registered: registered
                .split(',')
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_string)
                .collect(),
            shared: super::driver::docker_network(),
            gateway: gateway_container(),
            stacks: catalog
                .services
                .iter()
                .filter(|(name, _)| *name != app)
                .filter_map(|(name, service)| {
                    let stack = service.stack_spec.as_ref()?;
                    Some(stack.project_name.clone().unwrap_or(name.clone()))
                })
                .collect(),
        }
    }

    /// Decides on every network in `asked` and returns what to connect the
    /// container to: ids, so the network joined is the one that was checked.
    /// Without `docker` only the names count.
    pub async fn check(
        &self,
        app: &str,
        asked: &[String],
        docker: Option<&Docker>,
        moment: Moment,
    ) -> Result<Vec<String>, NetworkError> {
        if asked.is_empty() {
            return Ok(Vec::new());
        }
        let gateway_on = match docker {
            Some(docker) => self.gateway_networks(docker).await?,
            None => BTreeSet::new(),
        };
        let mut join = Vec::new();
        for name in asked {
            let found = match docker {
                Some(docker) => find_network(docker, name).await?,
                None => None,
            };
            // Docker also takes an id for a name: the found name counts.
            let real = found.as_ref().and_then(|n| n.name.as_deref());
            let real = real.unwrap_or(name);
            let labels = found.as_ref().and_then(|n| n.labels.as_ref());
            let another_stack = labels
                .and_then(|l| l.get(COMPOSE_PROJECT_LABEL))
                .is_some_and(|project| self.stacks.contains(project));
            if self.is_reserved(real)
                || gateway_on.contains(real)
                || labels.is_some_and(|l| l.contains_key(APP_LABEL))
                || another_stack
            {
                return Err(NetworkError::Refused(format!(
                    "sandbox.networks: '{name}' belongs to Amoeba or to another app, and no \
                     app may join it, not even when {APP_NETWORKS_ENV} lists it; remove it. To \
                     share a database, put it on a Docker network of its own and have an admin \
                     register that one in {APP_NETWORKS_ENV}"
                )));
            }
            if !self.registered.contains(real) {
                let problem = format!(
                    "sandbox.networks: '{name}' is not registered on this gateway; an admin \
                     adds the network's name to {APP_NETWORKS_ENV} (comma separated) in the \
                     gateway's environment and restarts it"
                );
                if moment == Moment::Install || STOP_APPS_ON_UNREGISTERED_NETWORKS {
                    return Err(NetworkError::Refused(problem));
                }
                tracing::warn!(
                    app,
                    "{problem}. The app was installed before and keeps the network, but \
                     cannot be installed again until then"
                );
            }
            join.push(found.and_then(|n| n.id).unwrap_or_else(|| name.clone()));
        }
        Ok(join)
    }

    /// Whether the name alone says the network is Amoeba's.
    fn is_reserved(&self, network: &str) -> bool {
        network == GATEWAY_NETWORK
            || network == EGRESS_NETWORK
            || network == self.shared
            || network.starts_with(APP_NETWORK_PREFIX)
    }

    /// The networks the gateway's own container is on, whatever they are
    /// called: a compose project prefixes the one its Docker proxy is on.
    async fn gateway_networks(&self, docker: &Docker) -> Result<BTreeSet<String>, NetworkError> {
        let Some(gateway) = &self.gateway else {
            return Ok(BTreeSet::new());
        };
        let found = docker
            .inspect_container(gateway, None::<InspectContainerOptions>)
            .await
            .map_err(NetworkError::Unknown)?;
        Ok(found
            .network_settings
            .and_then(|n| n.networks)
            .into_iter()
            .flat_map(|n| n.into_keys())
            .collect())
    }
}

async fn find_network(
    docker: &Docker,
    name: &str,
) -> Result<Option<bollard::models::Network>, NetworkError> {
    match docker
        .inspect_network(name, None::<InspectNetworkOptions<String>>)
        .await
    {
        Ok(network) => Ok(Some(network)),
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(None),
        Err(e) => Err(NetworkError::Unknown(e)),
    }
}

/// On the networks Amoeba makes for an app.
pub const APP_LABEL: &str = "amoeba.app";
/// On all `docker compose` makes.
pub(super) const COMPOSE_PROJECT_LABEL: &str = "com.docker.compose.project";

/// The refusal for a compose app whose name, which is also its compose
/// project, would make its networks and containers those of the gateway's own
/// project or of another app: `docker-engine` of an app named `amoeba` is the
/// gateway's `amoeba_docker-engine`, and `amoeba-app-a` with `b` is the network
/// of app `a_b`. `project` is the gateway's, when known.
pub fn reserved_stack_name(app: &str, project: Option<&str>) -> Option<String> {
    let taken = app.eq_ignore_ascii_case("amoeba")
        || project.is_some_and(|p| app.eq_ignore_ascii_case(p))
        || app.to_ascii_lowercase().starts_with(APP_NETWORK_PREFIX);
    taken.then(|| {
        format!(
            "a compose app cannot be named '{app}': Docker would take its networks and \
             containers for Amoeba's own; rename the app"
        )
    })
}

/// The gateway's container as Docker knows it.
#[derive(Debug, Default)]
pub struct GatewayNames {
    pub container: Option<String>,
    /// The compose project it runs in, if any.
    pub project: Option<String>,
}

pub async fn gateway_names() -> GatewayNames {
    inspect_gateway().await.unwrap_or_default()
}

async fn inspect_gateway() -> Option<GatewayNames> {
    let gateway = gateway_container()?;
    let format = format!("{{{{.Name}}}} {{{{index .Config.Labels \"{COMPOSE_PROJECT_LABEL}\"}}}}");
    let args = [
        "inspect",
        "--type",
        "container",
        "--format",
        &format,
        &gateway,
    ];
    let output = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let (name, project) = text.trim_end_matches('\n').split_once(' ')?;
    let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
    Some(GatewayNames {
        container: some(name.trim_start_matches('/')),
        project: some(project),
    })
}

/// Runs `docker <action>` on the containers made from `compose_file` and on no
/// others of `project`, which `docker compose` would include.
pub async fn on_stack_containers(
    project: &str,
    compose_file: &std::path::Path,
    action: &[&str],
) -> Result<(), String> {
    let file = std::path::absolute(compose_file).map_err(|e| e.to_string())?;
    let project = format!("label={COMPOSE_PROJECT_LABEL}={project}");
    let file = format!(
        "label={COMPOSE_PROJECT_LABEL}.config_files={}",
        file.display()
    );
    let ids = docker_output(&["ps", "-aq", "--filter", &project, "--filter", &file]).await?;
    let ids: Vec<&str> = ids.split_whitespace().collect();
    if ids.is_empty() {
        return Ok(());
    }
    docker_output(&[action, &ids].concat()).await.map(|_| ())
}

async fn docker_output(args: &[&str]) -> Result<String, String> {
    let output = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| format!("docker {}: {e}", args[0]))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("docker {}: {}", args[0], stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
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
        let found = |name: &str, id: &str, label: &str, network: &str| {
            serde_json::from_value::<ContainerInspectResponse>(serde_json::json!({
                "Id": id,
                "Name": format!("/{name}"),
                "Config": {"Hostname": "host-of-it", "Labels": {label: "x"}},
                "NetworkSettings": {"Networks": {network: {}}}
            }))
            .unwrap()
        };
        let gateway = "9a7e0c4d5e6f";
        let judge = |label, network| {
            judge_container("web", found("web", "77", label, network), Some(gateway))
        };
        assert!(matches!(judge("amoeba.spec", "none"), Named::App(_)));
        // From before the spec label: on an Amoeba network.
        for network in ["amoeba-net", "amoeba-app-web", "amoeba-egress"] {
            assert!(matches!(judge("a", network), Named::App(_)), "{network}");
        }
        // Made by hand, on the default bridge or none. Another app's network
        // does not make it this app's.
        for network in ["bridge", "none", "amoeba-app-db"] {
            assert!(matches!(judge("a", network), Named::Other(_)), "{network}");
        }
        // Caddy and the others beside the gateway are on `amoeba-net`.
        let composed = judge(COMPOSE_PROJECT_LABEL, "amoeba-net");
        assert!(matches!(composed, Named::Other(_)));

        // The gateway, known by its name, its id or its hostname, also when
        // `docker run` started it and even with an app's label.
        let itself = || found("web", "9a7e0c4d5e6f77", "amoeba.spec", "amoeba-net");
        for known_as in ["web", gateway, "host-of-it"] {
            let judged = judge_container("web", itself(), Some(known_as));
            assert!(matches!(judged, Named::Other(_)), "{known_as}");
        }
        // Found by the start of its id, it is not the app's container.
        let by_id = judge_container("9a7e", itself(), None);
        assert!(matches!(by_id, Named::None));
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

    fn isolated(compose: &str, egress: bool) -> Json {
        let mut doc = check_compose(compose, "web").unwrap();
        isolate_compose_network(&mut doc, "amoeba-app-web", "web", egress);
        doc
    }

    // @lat: [[gateway#Gateway is the only way in#Compose apps get their own network]]
    #[test]
    fn compose_apps_are_moved_off_the_shared_network() {
        let compose = "services:\n  web:\n    image: x\n    networks: [amoeba-net]\nnetworks:\n  amoeba-net:\n    external: true\n";
        let doc = isolated(compose, false);
        assert_eq!(doc["networks"]["amoeba-net"]["name"], "amoeba-app-web");
        assert_eq!(doc["networks"]["amoeba-net"]["external"], true);
        assert_eq!(doc["services"]["web"]["networks"][0], "amoeba-net");

        // With egress, services also join the shared egress network.
        let doc = isolated(compose, true);
        assert_eq!(doc["networks"][EGRESS_NETWORK]["name"], EGRESS_NETWORK);
        assert_eq!(doc["services"]["web"]["networks"][0], EGRESS_NETWORK);
        assert_eq!(doc["services"]["web"]["networks"][1], "amoeba-net");
    }

    #[test]
    fn a_compose_app_that_names_no_network_still_gets_its_own() {
        let compose = "services:\n  web: {image: x}\n  worker: {image: x}\n";
        let doc = isolated(compose, false);
        let own = serde_json::json!({"amoeba-net": {"external": true, "name": "amoeba-app-web"}});
        assert_eq!(doc["networks"], own, "and nothing else, so no way out");
        for service in ["web", "worker"] {
            let nets = &doc["services"][service]["networks"];
            assert_eq!(*nets, serde_json::json!(["amoeba-net"]));
        }
        let doc = isolated(compose, true);
        let nets = &doc["services"]["web"]["networks"];
        assert_eq!(*nets, serde_json::json!([EGRESS_NETWORK, "amoeba-net"]));
        assert_eq!(doc["networks"][EGRESS_NETWORK]["external"], true);
    }

    #[test]
    fn a_stacks_own_network_is_no_way_out_without_egress() {
        let compose = "services:\n  web: {image: x, networks: [back, default]}\n  db: {image: x, networks: {back: {}}}\nnetworks:\n  back:\n";
        let doc = isolated(compose, false);
        assert_eq!(doc["networks"]["back"]["internal"], true);
        // Compose would make `default` by itself, with a way out.
        assert_eq!(doc["networks"]["default"]["internal"], true);
        // The gateway reaches the primary service, and only that one.
        let web = &doc["services"]["web"]["networks"];
        assert_eq!(*web, serde_json::json!(["back", "default", "amoeba-net"]));
        assert_eq!(
            doc["services"]["db"]["networks"],
            serde_json::json!({"back": {}})
        );

        // An app that asked for egress keeps its networks as written.
        let doc = isolated(compose, true);
        assert!(doc["networks"]["back"].get("internal").is_none());
        let db = &doc["services"]["db"]["networks"];
        assert_eq!(*db, serde_json::json!({"back": {}}));
    }

    #[test]
    fn a_default_network_pointed_at_the_shared_one_is_moved_too() {
        let compose = "services:\n  web: {image: x}\nnetworks:\n  default: {name: amoeba-net, external: true}\n";
        let doc = isolated(compose, false);
        assert_eq!(doc["networks"]["default"]["name"], "amoeba-app-web");
        assert_eq!(doc["services"]["web"]["networks"][0], "default");
        assert_eq!(doc["networks"].as_object().unwrap().len(), 1);
    }

    /// A compose file whose only service, `web`, has `setting`, with `top`
    /// after it.
    fn stack(setting: &str, top: &str) -> String {
        format!("services:\n  web:\n    image: nginx:1.27-alpine\n    {setting}\n{top}")
    }

    fn compose_error(text: &str) -> String {
        check_compose(text, "pwn-test").expect_err(text)
    }

    /// One test per setting: each file is refused, and the error names the
    /// place and the setting.
    macro_rules! compose_refuses {
        ($($name:ident: $text:expr => $want:expr;)*) => {
            mod compose_refuses {
                use super::{compose_error, stack};
                $(#[test]
                fn $name() {
                    let error = compose_error(&$text);
                    assert!(error.contains($want), "{error}");
                    // Something to do about it, after the setting.
                    assert!(error.contains(';') || error.starts_with("invalid"), "{error}");
                })*
            }
        };
    }

    compose_refuses! {
        // Asked for in the report.
        privileged: stack("privileged: true", "") => "compose service 'web': privileged is not allowed";
        privileged_as_text: stack("privileged: \"yes\"", "") => "'web': privileged";
        privileged_from_a_variable: stack("privileged: ${P}", "") => "'web': privileged";
        cap_add_all: stack("cap_add: [ALL]", "") => "'web': cap_add";
        cap_add_sys_admin: stack("cap_add: [SYS_ADMIN]", "") => "'web': cap_add";
        cap_add_with_prefix_and_case: stack("cap_add: [cap_sys_ptrace]", "") => "'web': cap_add";
        cap_add_from_a_variable: stack("cap_add: [\"${C}\"]", "") => "'web': cap_add";
        host_root: stack("volumes: [\"/:/host\"]", "") => "'web': volumes entry 1";
        docker_socket: stack("volumes: [\"/var/run/docker.sock:/var/run/docker.sock\"]", "") => "'web': volumes entry 1";
        host_path_after_a_good_volume: stack("volumes: [\"data:/data\", \"./x:/x\"]", "volumes: {data: {}}\n") => "'web': volumes entry 2";
        host_path_in_home: stack("volumes: [\"~/.ssh:/x\"]", "") => "'web': volumes";
        host_path_long_form: stack("volumes: [{type: bind, source: /, target: /host}]", "") => "'web': volumes";
        host_path_as_volume_source: stack("volumes: [{type: volume, source: /etc, target: /x}]", "") => "'web': volumes";
        named_pipe: stack("volumes: [{type: npipe, source: x, target: /x}]", "") => "'web': volumes";
        windows_drive: stack("volumes: [\"c:/host:/x\"]", "volumes: {c: {}}\n") => "'web': volumes";
        volume_from_a_variable: stack("volumes: [\"${V}:/x\"]", "") => "'web': volumes";
        network_mode_host: stack("network_mode: host", "") => "'web': network_mode";
        pid_host: stack("pid: host", "") => "'web': pid";
        ipc_host: stack("ipc: host", "") => "'web': ipc";
        devices: stack("devices: [/dev/kmsg]", "") => "'web': devices";
        seccomp_unconfined: stack("security_opt: [\"seccomp=unconfined\"]", "") => "'web': security_opt";
        apparmor_unconfined: stack("security_opt: [\"apparmor:unconfined\"]", "") => "'web': security_opt";

        // Other settings with the same effect.
        include: stack("init: true", "include: [other.yaml]\n") => "include is not allowed";
        extends: stack("extends: {file: other.yaml, service: x}", "") => "'web': extends";
        network_of_a_container: stack("network_mode: \"container:amoeba\"", "") => "'web': network_mode";
        network_mode_bridge: stack("network_mode: bridge", "") => "'web': network_mode";
        network_of_an_unknown_service: stack("network_mode: \"service:other\"", "") => "'web': network_mode";
        pid_of_a_container: stack("pid: \"container:amoeba\"", "") => "'web': pid";
        ipc_of_a_container: stack("ipc: \"container:amoeba\"", "") => "'web': ipc";
        volumes_from: stack("volumes_from: [\"container:amoeba\"]", "") => "'web': volumes_from";
        volume_external: stack("init: true", "volumes: {data: {external: true}}\n") => "compose volume 'data': external";
        volume_name: stack("init: true", "volumes: {data: {name: amoeba_amoeba-data}}\n") => "compose volume 'data': name";
        volume_driver: stack("init: true", "volumes: {data: {driver: nfs}}\n") => "compose volume 'data': driver";
        volume_driver_opts: stack("init: true", "volumes: {data: {driver_opts: {type: none, o: bind, device: /}}}\n") => "compose volume 'data': driver_opts";
        network_of_another_app: stack("init: true", "networks: {other: {external: true, name: amoeba-app-notes}}\n") => "compose network 'other': name";
        network_external: stack("init: true", "networks: {amoeba-app-notes: {external: true}}\n") => "compose network 'amoeba-app-notes': external";
        network_external_old_form: stack("init: true", "networks: {x: {external: {name: amoeba-app-notes}}}\n") => "compose network 'x': external";
        network_driver: stack("init: true", "networks: {lan: {driver: macvlan}}\n") => "compose network 'lan': driver";
        network_driver_opts: stack("init: true", "networks: {lan: {driver_opts: {parent: eth0}}}\n") => "compose network 'lan': driver_opts";
        network_address_range: stack("init: true", "networks: {lan: {ipam: {config: [{subnet: 10.0.0.0/8}]}}}\n") => "compose network 'lan': ipam";
        network_endpoint_options: stack("networks: {lan: {driver_opts: {x: y}}}", "networks: {lan: {}}\n") => "'web': networks.lan.driver_opts";
        undeclared_network: stack("networks: [\"${N}\"]", "") => "'web': networks";
        env_file: stack("env_file: /etc/amoeba/.env", "") => "'web': env_file";
        label_file: stack("label_file: /etc/amoeba/.env", "") => "'web': label_file";
        build: stack("build: /etc/amoeba", "") => "'web': build";
        config_from_a_file: stack("configs: [c]", "configs: {c: {file: /etc/amoeba/users.json}}\n") => "compose config 'c': file";
        config_from_a_variable: stack("configs: [c]", "configs: {c: {environment: HTTPS_PROXY}}\n") => "compose config 'c': environment";
        secrets_from_a_file: stack("init: true", "secrets: {s: {file: /etc/amoeba/users.json}}\n") => "secrets is not allowed";
        secrets_of_a_service: stack("secrets: [s]", "") => "'web': secrets";
        credential_spec: stack("credential_spec: {file: x.json}", "") => "'web': credential_spec";
        use_api_socket: stack("use_api_socket: true", "") => "'web': use_api_socket";
        provider: stack("provider: {type: x}", "") => "'web': provider";
        post_start: stack("post_start: [{command: id, privileged: true}]", "") => "'web': post_start";
        pre_start: stack("pre_start: [{command: id}]", "") => "'web': pre_start";
        pre_stop: stack("pre_stop: [{command: id}]", "") => "'web': pre_stop";
        gpus: stack("gpus: all", "") => "'web': gpus";
        deploy_devices: stack("deploy: {resources: {reservations: {devices: [{capabilities: [gpu]}]}}}", "") => "'web': deploy: devices";
        runtime: stack("runtime: nvidia", "") => "'web': runtime";
        uts_host: stack("uts: host", "") => "'web': uts";
        userns_host: stack("userns_mode: host", "") => "'web': userns_mode";
        cgroup_host: stack("cgroup: host", "") => "'web': cgroup";
        cgroup_parent: stack("cgroup_parent: /", "") => "'web': cgroup_parent";
        device_cgroup_rules: stack("device_cgroup_rules: [\"a *:* rwm\"]", "") => "'web': device_cgroup_rules";
        log_driver: stack("logging: {driver: syslog, options: {syslog-address: \"tcp://x\"}}", "") => "'web': logging";
        setting_nobody_has_looked_at: stack("brand_new: 1", "") => "'web': brand_new is not allowed; remove it";
        top_level_nobody_has_looked_at: stack("init: true", "jobs: {}\n") => "compose file: jobs is not allowed";

        // The gateway's variables `docker compose` keeps.
        proxy_password: stack("command: \"echo ${HTTPS_PROXY}\"", "") => "$HTTPS_PROXY is not allowed";
        proxy_password_as_a_default: stack("command: \"echo ${A:-$https_proxy}\"", "") => "$https_proxy is not allowed";
        proxy_copied_by_list: stack("environment: [HTTPS_PROXY]", "") => "'web': environment";
        proxy_copied_by_mapping: stack("environment: {HTTPS_PROXY: }", "") => "'web': environment";
        variable_named_by_a_variable: stack("environment: [\"${N:-a=b}\"]", "") => "'web': environment";

        // Files Docker could read differently from this check.
        duplicate_setting: stack("init: true\n    init: false", "") => "invalid compose file";
        duplicate_service: "services:\n  web: {image: a}\n  web: {image: a, privileged: true}\n" => "invalid compose file";
        two_documents: "services: {web: {image: a}}\n---\nservices: {web: {image: a, privileged: true}}\n" => "invalid compose file";
        tag_reset: stack("privileged: !reset false", "") => "tag !reset is not allowed";
        tag_override: stack("ports: !override [\"80\"]", "") => "tag !override is not allowed";
        key_that_is_not_text: stack("environment: {1: a}", "") => "key is not text";
        merged_setting: "x-a: &a {privileged: true}\nservices:\n  web: {<<: *a, image: a}\n" => "'web': privileged";
        merge_through_a_merge: "x-a: &a {privileged: true}\nx-b: &b {<<: *a}\nservices:\n  web: {<<: [*b], image: a}\n" => "'web': privileged";
    }

    // @lat: [[gateway#Sandbox#Compose files that would reach the host]]
    #[test]
    fn compose_files_that_would_reach_the_host_are_refused() {
        // The report's own list, each with an address of the fix.
        for (setting, name) in [
            ("privileged: true", "privileged"),
            ("cap_add: [SYS_ADMIN]", "cap_add"),
            ("volumes: [\"/:/host\"]", "volumes"),
            ("volumes: [\"/var/run/docker.sock:/s\"]", "volumes"),
            ("network_mode: host", "network_mode"),
            ("pid: host", "pid"),
            ("ipc: host", "ipc"),
            ("devices: [/dev/kmsg]", "devices"),
            ("security_opt: [seccomp=unconfined]", "security_opt"),
        ] {
            let error = compose_error(&stack(setting, ""));
            let start = format!("compose service 'web': {name}");
            assert!(error.starts_with(&start), "{error}");
        }

        // What an ordinary stack uses passes, and what is written is what was
        // checked: plain JSON, with merges done.
        let ordinary = r#"
x-common: &common
  restart: unless-stopped
  logging: {driver: json-file, options: {max-size: 10m}}
services:
  web:
    <<: *common
    image: ${IMAGE:-nginx:1.27-alpine}
    privileged: false
    cap_drop: [ALL]
    cap_add: [NET_BIND_SERVICE, CAP_CHOWN, setuid]
    security_opt: ["no-new-privileges:true"]
    command: sh -c 'echo $$HTTPS_PROXY $HOME'
    environment: [TOKEN, "MESSAGE=${MESSAGE}"]
    depends_on: {db: {condition: service_healthy}}
    networks: [amoeba-net, back]
    configs: [{source: conf, target: /etc/app.conf}]
    ports: ["8080"]
    deploy: {resources: {limits: {cpus: "1", memory: 512M}}}
  db:
    <<: *common
    image: postgres:17
    environment: {POSTGRES_PASSWORD: , TZ: UTC}
    volumes:
      - data:/var/lib/postgresql/data
      - /scratch
      - data:/ro:ro
      - {type: volume, source: data, target: /again}
      - {type: tmpfs, target: /fast}
    networks: {back: {aliases: [database]}}
    shm_size: 128m
  side: {image: a, network_mode: "service:web", pid: "service:web", ipc: private}
networks:
  amoeba-net: {external: true}
  back: {driver: bridge}
volumes:
  data:
configs:
  conf: {content: "key=${MESSAGE}"}
"#;
        let doc = check_compose(ordinary, "shop").unwrap();
        assert_eq!(doc["services"]["db"]["restart"], "unless-stopped");
        let text = compose_text(&doc);
        assert_eq!(serde_json::from_str::<Json>(&text).unwrap(), doc);
        assert!(!text.contains("<<"), "{text}");
    }

    #[test]
    fn written_compose_file_reads_the_same_to_every_parser() {
        let odd = "services:\n  web:\n    image: a\n    labels: {a: \"yes\", b: \"0o17\", c: \"1:30\", d: \"x\\u2028y\\u0085z\"}\n";
        let doc = check_compose(odd, "web").unwrap();
        let text = compose_text(&doc);
        assert!(text.is_ascii(), "{text}");
        assert!(text.contains(r#""a": "yes""#) && text.contains(r"x\u2028y\u0085z"));
        assert_eq!(serde_json::from_str::<Json>(&text).unwrap(), doc);
        assert_eq!(serde_yaml::from_str::<Json>(&text).unwrap(), doc);
    }

    #[test]
    fn compose_errors_never_repeat_a_value() {
        for setting in [
            "privileged: hunter2",
            "cap_add: [hunter2]",
            "volumes: [\"/hunter2:/x\"]",
            "network_mode: hunter2",
            "security_opt: [hunter2]",
            "networks: [hunter2]",
            "logging: {driver: hunter2}",
            "env_file: hunter2",
            "environment: [\"HTTPS_PROXY\", \"PASSWORD=hunter2\"]",
            "command: hunter2 $HTTPS_PROXY",
        ] {
            let error = compose_error(&stack(setting, ""));
            assert!(!error.contains("hunter2"), "{error}");
        }
    }

    #[tokio::test]
    async fn network_rules_hold_without_docker_and_never_guess() {
        let rules = NetworkRules {
            registered: BTreeSet::from(["db".into(), "our-net".into()]),
            shared: "our-net".into(),
            ..Default::default()
        };
        let check = |name: &str, docker: Option<Docker>, moment| {
            let (rules, asked) = (rules.clone(), vec![name.to_string()]);
            async move { rules.check("a", &asked, docker.as_ref(), moment).await }
        };
        for name in ["amoeba-net", "our-net", "amoeba-egress", "amoeba-app-b"] {
            let refused = check(name, None, Moment::Start).await;
            assert!(matches!(refused, Err(NetworkError::Refused(_))), "{name}");
        }
        assert_eq!(check("db", None, Moment::Install).await.unwrap(), ["db"]);

        // A Docker that does not answer is no permission.
        let nowhere =
            Docker::connect_with_http("tcp://127.0.0.1:9", 5, bollard::API_DEFAULT_VERSION);
        let unknown = check("db", nowhere.ok(), Moment::Start).await;
        assert!(matches!(unknown, Err(NetworkError::Unknown(_))));

        // Nor is one that knows the network but not the gateway's container,
        // whose networks could then not be compared.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().fallback(|uri: axum::http::Uri| async move {
            let known = uri.path().contains("/networks/");
            let status = if known { 200 } else { 404 };
            let body = serde_json::json!({"Name": "db", "Id": "1", "message": "?"});
            let status = axum::http::StatusCode::from_u16(status).unwrap();
            (status, axum::Json(body))
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = format!("tcp://127.0.0.1:{port}");
        let docker = Docker::connect_with_http(&url, 5, bollard::API_DEFAULT_VERSION).unwrap();
        let asked = ["db".to_string()];
        assert_eq!(
            rules
                .check("a", &asked, Some(&docker), Moment::Start)
                .await
                .unwrap(),
            ["1"]
        );
        let lost = NetworkRules {
            gateway: Some("gone".into()),
            ..rules.clone()
        };
        let unknown = lost.check("a", &asked, Some(&docker), Moment::Start).await;
        assert!(matches!(unknown, Err(NetworkError::Unknown(_))));
    }

    #[test]
    fn compose_files_take_no_name_of_amoebas() {
        for (setting, problem) in [
            ("container_name: amoeba-caddy", "container_name"),
            ("container_name: \"${WHO}\"", "container_name"),
            ("hostname: 7", "hostname"),
        ] {
            let error = compose_error(&stack(setting, ""));
            let expected = format!("compose service 'web': {problem}");
            assert!(error.starts_with(&expected), "{error}");
        }
        assert!(check_compose(&stack("hostname: caddy", ""), "shop").is_ok());
    }

    #[test]
    fn an_app_named_like_the_gateway_is_refused() {
        let text = stack("init: true", "volumes: {amoeba-data: {}}\n");
        assert!(check_compose(&text, "amoeba").is_err());
        assert!(check_compose(&text, "other").is_ok());
        assert!(check_compose(&stack("init: true", ""), "amoeba").is_err());
    }

    #[test]
    fn docker_compose_keeps_only_the_variables_it_needs() {
        let vars = [
            ("PATH", "/bin"),
            ("HOME", "/root"),
            ("DOCKER_HOST", "tcp://socket-proxy:2375"),
            ("DOCKER_CONFIG", "/etc/docker-login"),
            ("HTTPS_PROXY", "http://proxy"),
            ("no_proxy", "localhost"),
            ("AMOEBA_LOCAL_JWT_SECRET", "s"),
            ("AMOEBA_AGE_SECRET_KEY", "s"),
            ("COMPOSE_FILE", "/x"),
            ("LD_PRELOAD", "/x"),
        ];
        let kept: Vec<String> = docker_cli_env(vars.iter().map(|(k, v)| (k.into(), v.into())))
            .into_iter()
            .map(|(k, _)| k.into_string().unwrap())
            .collect();
        assert_eq!(
            kept,
            [
                "PATH",
                "HOME",
                "DOCKER_HOST",
                "DOCKER_CONFIG",
                "HTTPS_PROXY",
                "no_proxy"
            ]
        );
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
