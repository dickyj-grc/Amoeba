//! The names Amoeba's own containers answer to. Docker lets any container on
//! a network answer to any name, so an app may not take one of these: the
//! gateway reaches its Docker proxy by name with an older
//! `docker-compose.hardened.yml`, and Caddy and the tunnels reach the gateway.

use super::sandbox::compose_doc;
use crate::config::schema::ServiceCatalog;
use serde_json::Value as Json;
use std::collections::BTreeSet;

/// Every `container_name` in this repository's Compose files, and the service
/// names one of those containers connects to.
const OWN_NAMES: &[&str] = &[
    "amoeba",
    "amoeba-caddy",
    "amoeba-cloudflared",
    "amoeba-grafana",
    "amoeba-jaeger",
    "amoeba-openai-tunnel",
    "amoeba-orchestrator",
    "amoeba-prometheus",
    "amoeba-socket-proxy",
    "orchestrator",
    "socket-proxy",
];

/// `DOCKER_HOST` once [`check_start`] found the name in it taken: nothing is
/// there, for the `docker` CLI and for the gateway's own client.
const TURNED_OFF: &str = "unix:///docker-is-turned-off/see-the-gateway-log";

/// The names no app may use.
pub struct Reserved(BTreeSet<String>);

impl Reserved {
    /// [`OWN_NAMES`], the host in `DOCKER_HOST`, and `gateway`, the gateway's
    /// container when Docker told its name.
    pub fn new(gateway: Option<String>) -> Self {
        let docker_host = std::env::var("DOCKER_HOST").unwrap_or_default();
        Reserved(
            OWN_NAMES
                .iter()
                .map(|n| n.to_string())
                .chain(docker_host_name(&docker_host))
                .chain(gateway)
                .map(|n| normal(&n))
                .collect(),
        )
    }

    pub fn check_app(&self, app: &str) -> Result<(), String> {
        if !self.0.contains(&normal(app)) {
            return Ok(());
        }
        Err(format!(
            "an app cannot be named '{app}': Amoeba's own containers use that name; rename the app"
        ))
    }

    /// Refuses a checked compose file that gives a service one of the names,
    /// or one that only Docker Compose will know.
    pub fn check_compose(&self, doc: &Json) -> Result<(), String> {
        for (service, setting, name) in compose_names(doc) {
            let problem = match name.as_str() {
                Some(name) if name.contains('$') => {
                    "is not allowed to contain a variable; write the name".to_string()
                }
                Some(name) if self.0.contains(&normal(name)) => format!(
                    "is not allowed to be '{name}', a name of Amoeba's own containers; choose \
                     another"
                ),
                Some(_) => continue,
                None => "must be text; put quotes around it".to_string(),
            };
            return Err(format!("compose service '{service}': {setting} {problem}"));
        }
        Ok(())
    }
}

/// Docker's DNS ignores case, and a trailing dot is not part of the name.
fn normal(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

/// Every name the file gives a container: `(service, setting, name)`.
fn compose_names(doc: &Json) -> Vec<(&str, &'static str, Json)> {
    let mut names = Vec::new();
    for (service, spec) in doc["services"].as_object().into_iter().flatten() {
        names.push((service.as_str(), "its name", service.as_str().into()));
        for key in ["container_name", "hostname"] {
            if let Some(name) = spec.get(key).filter(|n| !n.is_null()) {
                names.push((service, key, name.clone()));
            }
        }
        for network in spec["networks"]
            .as_object()
            .into_iter()
            .flat_map(|n| n.values())
        {
            match &network["aliases"] {
                Json::Null => {}
                Json::Array(list) => names.extend(
                    list.iter()
                        .map(|n| (service.as_str(), "aliases", n.clone())),
                ),
                other => names.push((service, "aliases", other.clone())),
            }
        }
    }
    names
}

/// The host in a `DOCKER_HOST` that names one instead of giving its address.
pub fn docker_host_name(docker_host: &str) -> Option<String> {
    let (scheme, _) = docker_host.split_once("://")?;
    if !matches!(scheme, "tcp" | "http" | "https") {
        return None;
    }
    let url = reqwest::Url::parse(docker_host).ok()?;
    let host = url.host_str()?.trim_matches(['[', ']']);
    host.parse::<std::net::IpAddr>()
        .is_err()
        .then(|| host.to_string())
}

/// Whether [`check_start`] kept the gateway away from Docker.
pub fn docker_is_off() -> bool {
    std::env::var("DOCKER_HOST").is_ok_and(|h| h == TURNED_OFF)
}

/// What an install or uninstall says then. Either could take the app off the
/// catalog, where the next start looks for it, while its container runs on.
pub const DOCKER_IS_OFF: &str = "Docker is turned off because an installed app uses the name this \
     gateway reaches Docker by, so apps cannot be installed or uninstalled; the gateway's log \
     says what an admin has to do";

/// What a gateway finds before it makes its first call to Docker.
#[derive(Debug, Default)]
pub struct Start {
    /// `DOCKER_HOST` to use instead, and why.
    pub refused: Option<(&'static str, String)>,
    pub warnings: Vec<String>,
}

/// Looks for apps installed before their names were checked. One that has the
/// name in `docker_host` could receive the gateway's Docker calls, with every
/// app's secrets, so then no call may be made: not even one to stop the app.
/// `catalog` is `None` on a first run.
pub fn check_start(catalog: Result<Option<ServiceCatalog>, String>, docker_host: &str) -> Start {
    let mut start = Start::default();
    let by_name = docker_host_name(docker_host);
    let mut taken = Vec::new();
    match catalog {
        Ok(catalog) => {
            let reserved = Reserved(OWN_NAMES.iter().map(|n| n.to_string()).collect());
            let mut services: Vec<_> = catalog.iter().flat_map(|c| &c.services).collect();
            services.sort_by_key(|(name, _)| *name);
            for (app, service) in services {
                let names = match &service.stack_spec {
                    Some(stack) => stack_names(stack),
                    None if service.container.is_some() => Ok(vec![app.clone()]),
                    None => continue,
                };
                if let Some(host) = &by_name {
                    match &names {
                        Ok(names) if !names.iter().any(|n| may_be(n, host)) => {}
                        Ok(_) => taken.push(format!("app '{app}' uses or may use that name")),
                        Err(e) => taken.push(format!("app '{app}' may use that name: {e}")),
                    }
                }
                for name in names.unwrap_or_default() {
                    if reserved.0.contains(&normal(&name)) {
                        start.warnings.push(format!(
                            "app '{app}' uses the name '{name}', which Amoeba's own containers \
                             use. It was installed before that was refused: uninstall it, and \
                             install it again with another name"
                        ));
                    }
                }
            }
        }
        Err(e) => taken.push(format!("the service catalog cannot be read: {e}")),
    }
    let Some(host) = by_name else {
        return start;
    };
    let fix = "With docker-compose.hardened.yml, fetch its new version and run `docker compose \
               ... up -d` again: it uses a fixed address. Otherwise put the address in \
               DOCKER_HOST";
    if !taken.is_empty() {
        let why = format!(
            "Docker is turned off: this gateway reaches Docker at the name '{host}', and {}. \
             That app's container could answer there and receive every Docker call, with the \
             apps' secrets. No app starts, and none can be installed or uninstalled, until this \
             is fixed. {fix}. Then uninstall the app",
            taken.join("; ")
        );
        start.refused = Some((TURNED_OFF, why));
    } else if host != "localhost" {
        start.warnings.push(format!(
            "this gateway reaches Docker at the name '{host}', which a container could answer \
             to. {fix}"
        ));
    }
    start
}

/// Whether `name`, from a compose file, is `host` once variables are filled in.
fn may_be(name: &str, host: &str) -> bool {
    name.contains('$') || normal(name) == normal(host)
}

/// The names a stack's containers have, or why that cannot be told.
fn stack_names(stack: &crate::config::schema::StackSpec) -> Result<Vec<String>, String> {
    let doc = match (&stack.compose_file, &stack.services) {
        (Some(path), _) => match std::fs::read_to_string(path) {
            Ok(text) => compose_doc(&text)?,
            // Docker Compose cannot have started it from there either.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("{path}: {e}")),
        },
        (None, Some(services)) => super::compose::generate_compose_document(stack, services),
        (None, None) => return Ok(Vec::new()),
    };
    // From before these were refused: names may come from another file.
    let services = doc["services"].as_object();
    if doc.get("include").is_some()
        || services.is_some_and(|s| s.values().any(|s| s.get("extends").is_some()))
    {
        return Err("its compose file reads another file".into());
    }
    Ok(compose_names(&doc)
        .into_iter()
        .map(|(_, _, name)| match name {
            Json::String(name) => name,
            other => other.to_string(),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_docker_host_is_a_name_or_an_address() {
        for (docker_host, name) in [
            ("tcp://socket-proxy:2375", Some("socket-proxy")),
            ("http://Socket-Proxy:2375", Some("socket-proxy")),
            ("https://docker.example.com", Some("docker.example.com")),
            ("tcp://10.214.213.2:2375", None),
            ("tcp://[fd00::2]:2375", None),
            ("unix:///var/run/docker.sock", None),
            ("", None),
        ] {
            let found = docker_host_name(docker_host).map(|n| normal(&n));
            assert_eq!(found.as_deref(), name, "{docker_host}");
        }
    }

    /// The Compose files are the source of [`OWN_NAMES`].
    // @lat: [[gateway#Gateway is the only way in#Names only Amoeba uses#Every name in the Compose files is reserved]]
    #[test]
    fn every_container_name_in_the_compose_files_is_reserved() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = vec![root.join("examples/observability/docker-compose.observability.yml")];
        for entry in std::fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if name.starts_with("docker-compose") && name.ends_with(".yml") {
                files.push(path);
            }
        }
        assert!(files.len() >= 6, "{files:?}");
        let mut found = 0;
        for file in files {
            for line in std::fs::read_to_string(&file).unwrap().lines() {
                if let Some(name) = line.trim().strip_prefix("container_name: ") {
                    found += 1;
                    assert!(OWN_NAMES.contains(&name), "{name} in {}", file.display());
                }
            }
        }
        assert!(found >= 8, "{found}");
    }

    /// Compose fills the variables in, so the texts must agree.
    // @lat: [[gateway#Gateway is the only way in#Names only Amoeba uses#The hardened file uses one fixed address]]
    #[test]
    fn the_hardened_file_reaches_docker_by_its_fixed_address() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(root.join("docker-compose.hardened.yml")).unwrap();
        let doc: Json = serde_yaml::from_str(&text.replace("!override", "")).unwrap();
        let address = |service: &str| {
            let networks = doc["services"][service]["networks"].as_object().unwrap();
            let mut all = networks.values().filter_map(|n| n["ipv4_address"].as_str());
            all.next().unwrap().to_string()
        };
        let proxy = address("socket-proxy");
        let docker_host = format!("DOCKER_HOST=tcp://{proxy}:2375");
        assert_eq!(doc["services"]["amoeba"]["environment"][0], *docker_host);

        let prefix = proxy.strip_suffix(".2").unwrap();
        assert!(prefix.starts_with("${AMOEBA_SOCKET_PROXY_PREFIX:-"));
        // Fixed too, or Docker could hand the proxy's address to the gateway
        // when both start again after a reboot.
        assert_eq!(address("amoeba"), format!("{prefix}.3"));
        let networks = doc["networks"].as_object().unwrap();
        assert_eq!(networks.len(), 1);
        // A new name: an old network keeps its range, and takes no address.
        assert!(!networks.contains_key("docker-api"));
        let network = networks.values().next().unwrap();
        assert_eq!(network["internal"], true);
        let subnet = network["ipam"]["config"][0]["subnet"].as_str();
        assert_eq!(subnet, Some(format!("{prefix}.0/29").as_str()));

        // Not where the apps' networks come from.
        let default = prefix.split(":-").nth(1).unwrap().trim_end_matches('}');
        let subnet: super::super::subnet::Ipv4Net = format!("{default}.0/29").parse().unwrap();
        let pool = super::super::subnet::DEFAULT_POOL.parse().unwrap();
        assert!(!subnet.overlaps(&pool));
    }

    #[test]
    fn a_catalog_that_cannot_be_read_hides_no_app() {
        let broken = || Err("broken".to_string());
        assert!(
            check_start(broken(), "tcp://socket-proxy:1")
                .refused
                .is_some()
        );
        assert!(check_start(broken(), "tcp://10.0.0.2:1").refused.is_none());
        assert!(check_start(broken(), "").refused.is_none());
    }
}
