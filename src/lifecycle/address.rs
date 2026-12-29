//! Finds and checks the address of an app's own container by asking the
//! Docker Engine, so that the gateway never calls an app by name.

use super::driver::{DriverError, SPEC_LABEL};
use super::sandbox;
use bollard::Docker;
use bollard::container::{InspectContainerOptions, ListContainersOptions};
use bollard::errors::Error as BollardError;
use bollard::models::{ContainerInspectResponse, ContainerSummary, EndpointSettings};
use bollard::network::InspectNetworkOptions;
use std::collections::HashMap;
use std::fmt;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Docker must answer an address question within this time.
const ADDRESS_TIMEOUT: Duration = Duration::from_secs(5);
/// How long an answer counts, from when Docker was asked. Docker may give a
/// dead container's address to another one, so this is also the longest that
/// HTTP requests can go on to an address after its container died.
const REMEMBER: Duration = Duration::from_secs(1);
/// How long a request waits for Docker when the last address may be used.
const OUTAGE_WAIT: Duration = Duration::from_millis(250);
const COMPOSE_PROJECT: &str = sandbox::COMPOSE_PROJECT_LABEL;
const COMPOSE_SERVICE: &str = "com.docker.compose.service";
const COMPOSE_NUMBER: &str = "com.docker.compose.container-number";
const COMPOSE_ONEOFF: &str = "com.docker.compose.oneoff";

/// Finds the address of an app's own container, so the gateway never asks
/// Docker's DNS for an app's name. The gateway sits on every app's network,
/// and any app may give its containers any name or alias, so a name may
/// answer with another app's container.
pub struct AppAddress {
    docker: Option<Docker>,
    /// The gateway's own container.
    gateway: String,
    pub(super) owner: Owner,
    network: AppNetwork,
    /// Where `/proc` and `/sys` are; another place in tests.
    root: PathBuf,
}

/// Whether an address is that of the app's own container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held {
    Yes,
    No,
    /// Docker did not say, and the last address may not be used without it.
    Unknown,
}

/// How old Docker's answer may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Since {
    /// Asked at most [`REMEMBER`] ago.
    Recently,
    /// Asked from now on.
    Now,
}

/// What Docker last said about an app's address. Kept in
/// `ServiceRuntimeState`, which forgets it with the address.
#[derive(Default)]
pub struct AddressMemory {
    /// Held while Docker is asked, so an app has one question at a time.
    turn: tokio::sync::Mutex<()>,
    state: Mutex<MemoryState>,
    /// Never held together with `state`.
    interface: Mutex<Option<Reading>>,
}

/// What [`AppAddress::interface_to`] last said.
struct Reading {
    began: Instant,
    host: String,
    interface: Option<String>,
}

#[derive(Default)]
struct MemoryState {
    /// Counts the times all was forgotten, so that the answer to a question
    /// from before is not kept.
    round: u64,
    known: Option<Known>,
    last: Option<Answer>,
    asking_since: Option<Instant>,
}

/// The app's container as Docker last confirmed it.
#[derive(Debug, Clone)]
struct Known {
    owner: Owner,
    network: AppNetwork,
    found: Found,
    ip: String,
    /// See [`AppAddress::interface_to`].
    interface: Option<String>,
    /// Whether only the app and the gateway were on the app's own network;
    /// never so on the shared one.
    alone: bool,
}

struct Answer {
    /// When Docker was asked or, without an answer, when that was given up:
    /// the next requests are then told at once, not after the same wait.
    at: Instant,
    host: String,
    held: Held,
}

impl AddressMemory {
    pub fn forget(&self) {
        let mut state = self.state.lock().unwrap();
        state.round += 1;
        state.known = None;
        state.last = None;
    }

    /// Whether Docker failed to answer last time, or is taking long now.
    fn docker_is_failing(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.last.as_ref().is_some_and(|a| a.held == Held::Unknown)
            || state
                .asking_since
                .is_some_and(|t| t.elapsed() >= OUTAGE_WAIT)
    }
}

/// Whose container it must be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Owner {
    /// The container Amoeba made under this name.
    Container(String),
    /// A container of this Compose project, reached as `service`.
    Stack { project: String, service: String },
}

impl fmt::Display for Owner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Owner::Container(name) => f.write_str(name),
            Owner::Stack { project, .. } => f.write_str(project),
        }
    }
}

/// Which network the address must be on.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AppNetwork {
    /// A sandboxed app: only the network it shares with the gateway alone.
    Own(String),
    /// Any other service: the shared one, else another the gateway is on.
    Shared(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    id: String,
    network: String,
}

impl AppAddress {
    /// `None` when names cannot be confused: the gateway is not in a
    /// container, so Docker's DNS never answers it, or a service written by
    /// hand names an IP address or `localhost`, which DNS is not asked for.
    pub(super) fn new(
        docker: Option<Docker>,
        owner: Owner,
        host: &str,
        app: &str,
        sandboxed: bool,
        shared: &str,
    ) -> Option<Arc<Self>> {
        let gateway = sandbox::gateway_container()?;
        if !sandboxed && (host == "localhost" || host.parse::<std::net::IpAddr>().is_ok()) {
            return None;
        }
        Some(Arc::new(Self {
            docker,
            gateway,
            owner,
            network: if sandboxed {
                AppNetwork::Own(sandbox::network_name(app))
            } else {
                AppNetwork::Shared(shared.to_string())
            },
            root: PathBuf::from("/"),
        }))
    }

    /// A sandboxed stack's, with no connection to Docker.
    #[cfg(test)]
    pub(super) fn without_docker(project: &str, service: &str) -> Arc<Self> {
        Arc::new(Self {
            docker: None,
            gateway: "gateway".into(),
            owner: Owner::Stack {
                project: project.into(),
                service: service.into(),
            },
            network: AppNetwork::Own(sandbox::network_name(project)),
            root: PathBuf::from("/"),
        })
    }

    fn docker(&self) -> Result<&Docker, DriverError> {
        self.docker.as_ref().ok_or_else(|| {
            DriverError::Unavailable("no connection to the local Docker Engine".to_string())
        })
    }

    /// The address of the app's running container now, `None` when it has
    /// none on the right network.
    pub(super) async fn look_up(&self) -> Result<Option<String>, DriverError> {
        let found = tokio::time::timeout(ADDRESS_TIMEOUT, self.find())
            .await
            .unwrap_or_else(|_| Err(too_slow()))?;
        Ok(found.map(|(_, ip)| ip))
    }

    async fn find(&self) -> Result<Option<(Found, String)>, DriverError> {
        let (AppNetwork::Own(network) | AppNetwork::Shared(network)) = &self.network;
        let candidates = self.own_containers().await?;
        for (id, on) in &candidates {
            if let Some((network, ip)) = address_on(on, network) {
                return Ok(Some((found(id, network), ip)));
            }
        }
        if candidates.is_empty() || matches!(self.network, AppNetwork::Own(_)) {
            return Ok(None);
        }
        // A stack written by hand may meet the gateway on another network.
        let gateway = self.inspect(&self.gateway).await?;
        let mut shared: Vec<String> = gateway
            .map(|c| networks_of(c).into_keys().collect())
            .unwrap_or_default();
        shared.retain(|n| !n.starts_with(&sandbox::network_name("")));
        shared.sort();
        for (id, on) in &candidates {
            if let Some((network, ip)) = shared.iter().find_map(|n| address_on(on, n)) {
                return Ok(Some((found(id, network), ip)));
            }
        }
        Ok(None)
    }

    /// The app's own running containers that may serve it, best first, with
    /// the networks each is on.
    async fn own_containers(&self) -> Result<Vec<OwnContainer>, DriverError> {
        match &self.owner {
            Owner::Container(name) => {
                let Some(container) = self.inspect(name).await? else {
                    return Ok(vec![]);
                };
                Ok(made_as(&container, name)
                    .then(|| container.id.clone())
                    .flatten()
                    .map(|id| (id, networks_of(container)))
                    .into_iter()
                    .collect())
            }
            Owner::Stack { project, service } => {
                let stack = self.stack(project).await?;
                if stack.iter().any(|c| c.service.as_deref() == Some(service)) {
                    return Ok(stack
                        .into_iter()
                        .filter(|c| c.service.as_deref() == Some(service))
                        .map(|c| (c.id, c.networks))
                        .collect());
                }
                // Not a service of the file: a name or alias within it.
                let mut named = Vec::new();
                for c in stack {
                    if let Some(container) = self.inspect(&c.id).await?
                        && answers_to(&container, service)
                    {
                        named.push((c.id, networks_of(container)));
                    }
                }
                Ok(named)
            }
        }
    }

    /// The running containers of the app's Compose project.
    async fn stack(&self, project: &str) -> Result<Vec<StackContainer>, DriverError> {
        let filter = format!("{COMPOSE_PROJECT}={project}");
        let listed = self
            .docker()?
            .list_containers(Some(ListContainersOptions {
                filters: HashMap::from([("label".to_string(), vec![filter])]),
                ..Default::default()
            }))
            .await?;
        Ok(stack_containers(listed, project))
    }

    async fn inspect(&self, name: &str) -> Result<Option<ContainerInspectResponse>, DriverError> {
        match self
            .docker()?
            .inspect_container(name, None::<InspectContainerOptions>)
            .await
        {
            Ok(container) => Ok(Some(container)),
            Err(BollardError::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Whether `host` is the address of the app's container. Requests that
    /// come together share one question to Docker.
    ///
    /// While Docker does not answer, a last address that
    /// [`Self::is_safe_without_docker`] still counts: the first request waits
    /// [`OUTAGE_WAIT`] for Docker, the ones after it do not.
    pub(super) async fn holds(
        self: &Arc<Self>,
        memory: &Arc<AddressMemory>,
        host: &str,
        since: Since,
    ) -> Held {
        let now = Instant::now();
        let oldest = match since {
            Since::Recently => now.checked_sub(REMEMBER).unwrap_or(now),
            Since::Now => now,
        };
        let held = match self.remembered(memory, host, oldest) {
            Some(held) => held,
            None => {
                // On a task of its own, so that the answer is kept even when
                // nobody waits for it any more.
                let ask = self
                    .clone()
                    .ask(memory.clone(), host.to_string(), oldest, now);
                if !self.is_safe_without_docker(memory, host) {
                    tokio::spawn(ask).await.unwrap_or(Held::Unknown)
                } else if memory.docker_is_failing() {
                    if memory.turn.try_lock().is_ok() {
                        tokio::spawn(ask);
                    }
                    Held::Unknown
                } else {
                    match tokio::time::timeout(OUTAGE_WAIT, tokio::spawn(ask)).await {
                        Ok(Ok(held)) => held,
                        _ => Held::Unknown,
                    }
                }
            }
        };
        if held == Held::Unknown && self.is_safe_without_docker(memory, host) {
            return Held::Yes;
        }
        held
    }

    /// The answer from `oldest` or later. A yes no longer
    /// counts when the gateway's interface changed: the network was removed.
    fn remembered(&self, memory: &AddressMemory, host: &str, oldest: Instant) -> Option<Held> {
        let interface = self.interface_since(memory, host, Instant::now());
        let state = memory.state.lock().unwrap();
        let last = state.last.as_ref()?;
        if last.at < oldest || last.host != host {
            return None;
        }
        if last.held == Held::Yes && !state.known.as_ref()?.is_for(self, host, &interface) {
            return None;
        }
        Some(last.held)
    }

    /// Whether `host` can be nobody else's, whatever happened to the app's
    /// container since Docker confirmed it: it is on the app's own network,
    /// where only the app and the gateway were, and the gateway is still on
    /// that same network.
    fn is_safe_without_docker(&self, memory: &AddressMemory, host: &str) -> bool {
        let interface = self.interface_since(memory, host, Instant::now());
        let state = memory.state.lock().unwrap();
        state
            .known
            .as_ref()
            .is_some_and(|k| k.alone && k.interface.is_some() && k.is_for(self, host, &interface))
    }

    /// Asks Docker once it is this question's turn, unless the one before it
    /// brought an answer that is recent enough. `began` is when the request
    /// began to wait.
    async fn ask(
        self: Arc<Self>,
        memory: Arc<AddressMemory>,
        host: String,
        oldest: Instant,
        began: Instant,
    ) -> Held {
        let left = || ADDRESS_TIMEOUT.saturating_sub(began.elapsed());
        let Ok(_turn) = tokio::time::timeout(left(), memory.turn.lock()).await else {
            return Held::Unknown;
        };
        if let Some(held) = self.remembered(&memory, &host, oldest) {
            return held;
        }
        let asked = Instant::now();
        let (round, known) = {
            let mut state = memory.state.lock().unwrap();
            state.asking_since = Some(asked);
            (state.round, state.known.clone())
        };
        let answer = tokio::time::timeout(left(), self.confirm(known, &host))
            .await
            .unwrap_or_else(|_| Err(too_slow()));
        let held = match &answer {
            Ok(Some(_)) => Held::Yes,
            Ok(None) => Held::No,
            Err(e) => {
                tracing::warn!(app = %self.owner, "cannot check the app's address: {e}");
                Held::Unknown
            }
        };
        let mut state = memory.state.lock().unwrap();
        state.asking_since = None;
        if state.round == round {
            if let Ok(known) = answer {
                state.known = known;
            }
            let at = match held {
                Held::Unknown => Instant::now(),
                Held::Yes | Held::No => asked,
            };
            state.last = Some(Answer { at, host, held });
        }
        held
    }

    /// The app's container if it has `host` now, asked by its ID when it is
    /// `known`, else looked up.
    async fn confirm(
        &self,
        known: Option<Known>,
        host: &str,
    ) -> Result<Option<Known>, DriverError> {
        let interface = self.interface_to(host);
        if let Some(known) = known.filter(|k| k.is_for(self, host, &interface)) {
            let container = self.inspect(&known.found.id).await?;
            let held = container.is_some_and(|c| {
                c.id.as_deref() == Some(known.found.id.as_str())
                    && is_running(&c)
                    && address_on(&networks_of(c), &known.found.network)
                        .is_some_and(|(_, ip)| ip == host)
            });
            return Ok(held.then_some(known));
        }
        let Some((found, ip)) = self.find().await?.filter(|(_, ip)| ip == host) else {
            return Ok(None);
        };
        let alone = match &self.network {
            AppNetwork::Own(network) => self.is_alone_on(network).await?,
            AppNetwork::Shared(_) => false,
        };
        Ok(Some(Known {
            owner: self.owner.clone(),
            network: self.network.clone(),
            found,
            ip,
            interface,
            alone,
        }))
    }

    /// Whether only the app's own containers and the gateway are on
    /// `network`. No app can join it later (`sandbox::NetworkRules`).
    async fn is_alone_on(&self, network: &str) -> Result<bool, DriverError> {
        let mut own: Vec<String> = match &self.owner {
            Owner::Container(_) => self
                .own_containers()
                .await?
                .into_iter()
                .map(|c| c.0)
                .collect(),
            Owner::Stack { project, .. } => {
                let stack = self.stack(project).await?;
                stack.into_iter().map(|c| c.id).collect()
            }
        };
        if let Some(gateway) = self.inspect(&self.gateway).await? {
            own.extend(gateway.id);
        }
        let on = self
            .docker()?
            .inspect_network(network, None::<InspectNetworkOptions<String>>)
            .await?
            .containers
            .unwrap_or_default();
        let stranger = on.into_iter().find(|(id, _)| !own.contains(id));
        if let Some((id, container)) = &stranger {
            tracing::warn!(
                app = %self.owner,
                "container '{}' is on the app's own network '{network}'; while Docker does not \
                 answer, the app gets no requests",
                container.name.as_deref().unwrap_or(id)
            );
        }
        Ok(stranger.is_none())
    }

    /// [`Self::interface_to`], read at `came` or later. Requests that come
    /// together share a reading: the kernel answers one at a time, so with a
    /// reading each they would wait in line.
    fn interface_since(&self, memory: &AddressMemory, host: &str, came: Instant) -> Option<String> {
        let mut last = memory.interface.lock().unwrap();
        if let Some(reading) = last.as_ref()
            && reading.began >= came
            && reading.host == host
        {
            return reading.interface.clone();
        }
        let began = Instant::now();
        let interface = self.interface_to(host);
        *last = Some(Reading {
            began,
            host: host.to_string(),
            interface: interface.clone(),
        });
        interface
    }

    /// The gateway's network interface that `ip` is directly reachable on: its
    /// name, index and hardware address. It changes when Docker removes the
    /// network and makes another, and is read without asking Docker.
    fn interface_to(&self, ip: &str) -> Option<String> {
        let ip: Ipv4Addr = ip.parse().ok()?;
        if ip.is_loopback() {
            return Some("lo".to_string());
        }
        let routes = std::fs::read_to_string(self.root.join("proc/net/route")).ok()?;
        let name = interface_in(&routes, ip)?;
        let of = |what: &str| {
            let path = self.root.join("sys/class/net").join(&name).join(what);
            std::fs::read_to_string(path).ok()
        };
        Some(format!(
            "{name} {} {}",
            of("ifindex")?.trim(),
            of("address")?.trim()
        ))
    }
}

impl Known {
    /// Whether this is about `host` for this app, on the network the gateway
    /// is on now: `interface` is its interface to `host`.
    fn is_for(&self, app: &AppAddress, host: &str, interface: &Option<String>) -> bool {
        self.owner == app.owner
            && self.network == app.network
            && self.ip == host
            && self.interface == *interface
    }
}

/// The interface in `/proc/net/route` with the narrowest network that has
/// `ip` on it. Numbers there are in the machine's byte order.
fn interface_in(routes: &str, ip: Ipv4Addr) -> Option<String> {
    let number = |s: &str| u32::from_str_radix(s, 16).ok();
    let ip = u32::from_ne_bytes(ip.octets());
    routes
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [name, network, gateway, _, _, _, _, mask, ..] = fields[..] else {
                return None;
            };
            let mask = number(mask)?;
            (number(gateway)? == 0 && mask != 0 && ip & mask == number(network)?)
                .then(|| (mask.count_ones(), name.to_string()))
        })
        .max_by_key(|(width, _)| *width)
        .map(|(_, name)| name)
}

type OwnContainer = (String, HashMap<String, EndpointSettings>);

fn too_slow() -> DriverError {
    DriverError::Unavailable("the Docker Engine did not answer in time".to_string())
}

fn found(id: &str, network: String) -> Found {
    Found {
        id: id.to_string(),
        network,
    }
}

/// The container's IPv4 address on `network`, with that network's name.
fn address_on(
    networks: &HashMap<String, EndpointSettings>,
    network: &str,
) -> Option<(String, String)> {
    let ip = networks.get(network)?.ip_address.clone()?;
    (!ip.is_empty()).then(|| (network.to_string(), ip))
}

fn networks_of(container: ContainerInspectResponse) -> HashMap<String, EndpointSettings> {
    container
        .network_settings
        .and_then(|n| n.networks)
        .unwrap_or_default()
}

fn is_running(container: &ContainerInspectResponse) -> bool {
    container
        .state
        .as_ref()
        .is_some_and(|s| s.running == Some(true) && s.restarting != Some(true))
}

/// Whether this is the running container Amoeba made as `name`. Docker also
/// finds a container by the start of its ID, so the name is compared.
fn made_as(container: &ContainerInspectResponse, name: &str) -> bool {
    let labelled = container
        .config
        .as_ref()
        .and_then(|c| c.labels.as_ref())
        .is_some_and(|l| l.contains_key(SPEC_LABEL));
    labelled && is_running(container) && plain_name(container.name.as_deref()) == Some(name)
}

fn plain_name(name: Option<&str>) -> Option<&str> {
    name.map(|n| n.trim_start_matches('/'))
}

/// Whether a container of the stack goes by `host` in it.
fn answers_to(container: &ContainerInspectResponse, host: &str) -> bool {
    let hostname = container
        .config
        .as_ref()
        .and_then(|c| c.hostname.as_deref());
    let networks = container
        .network_settings
        .as_ref()
        .and_then(|n| n.networks.as_ref());
    plain_name(container.name.as_deref()) == Some(host)
        || hostname == Some(host)
        || networks.is_some_and(|n| {
            n.values().any(|e| {
                [&e.aliases, &e.dns_names]
                    .into_iter()
                    .flatten()
                    .flatten()
                    .any(|name| name == host)
            })
        })
}

struct StackContainer {
    id: String,
    service: Option<String>,
    networks: HashMap<String, EndpointSettings>,
}

/// The running containers Compose made for `project`, in a fixed order.
/// Compose writes its own labels over any the file or image sets. An image
/// app's container keeps its image's labels, which may name any project, but
/// Amoeba marks it with [`SPEC_LABEL`], so it is never taken for a stack's.
fn stack_containers(listed: Vec<ContainerSummary>, project: &str) -> Vec<StackContainer> {
    let mut own: Vec<(u32, StackContainer)> = listed
        .into_iter()
        .filter_map(|c| {
            let labels = c.labels?;
            let is = |key: &str, value: &str| labels.get(key).is_some_and(|v| v == value);
            if !is(COMPOSE_PROJECT, project)
                || is(COMPOSE_ONEOFF, "True")
                || labels.contains_key(SPEC_LABEL)
                || c.state.as_deref() != Some("running")
            {
                return None;
            }
            let number = labels.get(COMPOSE_NUMBER).and_then(|n| n.parse().ok());
            let container = StackContainer {
                id: c.id?,
                service: labels.get(COMPOSE_SERVICE).cloned(),
                networks: c.network_settings?.networks?,
            };
            Some((number.unwrap_or(u32::MAX), container))
        })
        .collect();
    own.sort_by(|(a, x), (b, y)| (a, &x.id).cmp(&(b, &y.id)));
    own.into_iter().map(|(_, c)| c).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A listed container of project `crm`, service `web`, at 10.213.0.`ip`.
    fn listed(id: &str, ip: u8, labels: &[(&str, &str)]) -> ContainerSummary {
        let mut all = HashMap::from([
            (COMPOSE_PROJECT.to_string(), "crm".to_string()),
            (COMPOSE_SERVICE.to_string(), "web".to_string()),
        ]);
        all.extend(labels.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        serde_json::from_value(json!({
            "Id": id, "Labels": all, "State": "running",
            "NetworkSettings": { "Networks": {
                "amoeba-app-crm": { "IPAddress": format!("10.213.0.{ip}") }
            } }
        }))
        .unwrap()
    }

    fn ids(listed: Vec<ContainerSummary>) -> Vec<String> {
        let stack = stack_containers(listed, "crm");
        stack.into_iter().map(|c| c.id).collect()
    }

    fn inspected(value: serde_json::Value) -> ContainerInspectResponse {
        serde_json::from_value(value).unwrap()
    }

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#Only the app's own containers count]]
    #[test]
    fn labels_from_a_package_do_not_make_a_container_the_stacks() {
        let mut stopped = listed("stopped", 9, &[]);
        stopped.state = Some("exited".into());
        let found = ids(vec![
            listed("other", 2, &[(COMPOSE_PROJECT, "evil")]),
            // An image app whose image claims to be this stack's service.
            listed("spoof", 3, &[(SPEC_LABEL, "0123"), (COMPOSE_NUMBER, "0")]),
            listed("one-off", 4, &[(COMPOSE_ONEOFF, "True")]),
            stopped,
            listed("own", 5, &[(COMPOSE_NUMBER, "1")]),
        ]);
        assert_eq!(found, ["own"]);
    }

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#One replica serves]]
    #[test]
    fn the_first_replica_is_chosen_whatever_the_order_listed() {
        let replica = |id, n| listed(id, 2, &[(COMPOSE_NUMBER, n)]);
        for listed in [
            vec![replica("a", "10"), replica("b", "2"), replica("c", "1")],
            vec![replica("c", "1"), replica("a", "10"), replica("b", "2")],
        ] {
            assert_eq!(ids(listed), ["c", "b", "a"]);
        }
    }

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#Only its own network counts]]
    #[test]
    fn an_address_counts_only_on_the_network_asked_for() {
        let on: HashMap<String, EndpointSettings> = serde_json::from_value(json!({
            "amoeba-egress": { "IPAddress": "172.20.0.5" },
            "amoeba-app-crm": { "IPAddress": "10.213.0.2" },
            "amoeba-net": { "IPAddress": "" }
        }))
        .unwrap();
        let ip = |network| address_on(&on, network).map(|(_, ip)| ip);
        assert_eq!(ip("amoeba-app-crm").as_deref(), Some("10.213.0.2"));
        assert_eq!(ip("amoeba-app-evil"), None, "not on it");
        assert_eq!(ip("amoeba-net"), None, "on it without an address");
    }

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#Which other network counts]]
    #[tokio::test]
    async fn another_shared_network_counts_only_for_an_unsandboxed_service() {
        let engine = Engine::start().await;
        let on = |networks: serde_json::Value| {
            let mut container = engine.container.lock().unwrap();
            container.as_mut().unwrap()["NetworkSettings"]["Networks"] = networks;
        };
        let team = || json!({ "IPAddress": "172.30.0.2" });

        on(json!({ "team": team() }));
        let shared = engine.shared().look_up().await.unwrap();
        assert_eq!(shared.as_deref(), Some("172.30.0.2"));
        assert_eq!(engine.own().look_up().await.unwrap(), None, "sandboxed");

        // The gateway is on every app's network, but not to reach others.
        on(json!({ "amoeba-app-evil": { "IPAddress": "10.213.0.18" } }));
        assert_eq!(engine.shared().look_up().await.unwrap(), None);
        on(json!({ "amoeba-app-evil": { "IPAddress": "10.213.0.18" }, "team": team() }));
        let shared = engine.shared().look_up().await.unwrap();
        assert_eq!(shared.as_deref(), Some("172.30.0.2"));
    }

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#An image app is the container Amoeba made]]
    #[test]
    fn an_image_app_is_the_running_container_amoeba_made() {
        let container = |name: &str, labels: serde_json::Value, state: serde_json::Value| {
            inspected(json!({ "Name": name, "Config": { "Labels": labels }, "State": state }))
        };
        let spec = || json!({ SPEC_LABEL: "0123" });
        let up = || json!({ "Running": true });
        assert!(made_as(&container("/crm", spec(), up()), "crm"));
        assert!(!made_as(&container("/crm", json!({}), up()), "crm"));
        // Found because its ID starts with the app's name.
        assert!(!made_as(&container("/evil", spec(), up()), "crm"));
        for state in [
            json!({ "Running": false }),
            json!({ "Running": true, "Restarting": true }),
        ] {
            assert!(!made_as(&container("/crm", spec(), state), "crm"));
        }
    }

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#A primary service that is an alias]]
    #[test]
    fn a_stack_may_be_reached_under_an_alias_of_its_own() {
        let container = inspected(json!({
            "Name": "/crm-web-1", "Config": { "Hostname": "front" },
            "NetworkSettings": { "Networks": { "n": { "Aliases": ["site"], "DNSNames": ["www"] } } }
        }));
        for name in ["crm-web-1", "front", "site", "www"] {
            assert!(answers_to(&container, name), "{name}");
        }
        assert!(!answers_to(&container, "db"));
    }

    const CRM: &str = "10.213.0.2";

    /// A Docker Engine with `crm`'s container at [`CRM`].
    struct Engine {
        port: u16,
        /// Its answer about the container, else 404.
        container: Mutex<Option<serde_json::Value>>,
        /// Containers on the app's network, by ID.
        on_network: Mutex<Vec<&'static str>>,
        delay: Mutex<Duration>,
        /// Questions about the container by its ID, and all others.
        asked: Mutex<u32>,
        looked_up: Mutex<u32>,
        /// The gateway's `/proc` and `/sys`.
        root: tempfile::TempDir,
    }

    impl Engine {
        async fn start() -> Arc<Self> {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let engine = Arc::new(Engine {
                port: listener.local_addr().unwrap().port(),
                container: Mutex::new(Some(json!({
                    "Id": "web", "State": { "Running": true },
                    "NetworkSettings": { "Networks": {
                        "amoeba-app-crm": { "IPAddress": CRM },
                        "amoeba-net": { "IPAddress": CRM }
                    } }
                }))),
                on_network: Mutex::new(vec!["web", "gateway"]),
                delay: Mutex::default(),
                asked: Mutex::default(),
                looked_up: Mutex::default(),
                root: tempfile::tempdir().unwrap(),
            });
            engine.interface("eth1", "7");
            let answers = engine.clone();
            let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
                let engine = answers.clone();
                async move { engine.answer(uri.path()).await }
            });
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            engine
        }

        async fn answer(&self, path: &str) -> (axum::http::StatusCode, String) {
            if path.ends_with("/containers/gateway/json") {
                let gateway = json!({ "Id": "gateway", "NetworkSettings": { "Networks": {
                    "amoeba-app-crm": {}, "amoeba-app-evil": {}, "team": {}
                } } });
                return (axum::http::StatusCode::OK, gateway.to_string());
            }
            let by_id = path.ends_with("/containers/web/json");
            *if by_id { &self.asked } else { &self.looked_up }
                .lock()
                .unwrap() += 1;
            // Docker looks first and answers late.
            let container = self.container.lock().unwrap().clone();
            let delay = *self.delay.lock().unwrap();
            tokio::time::sleep(delay).await;
            let ok = |v: serde_json::Value| (axum::http::StatusCode::OK, v.to_string());
            if path.contains("/networks/") {
                let on = self.on_network.lock().unwrap().clone();
                let on: HashMap<_, _> = on.iter().map(|id| (id, json!({ "Name": id }))).collect();
                return ok(json!({ "Containers": on }));
            }
            let Some(mut container) = container else {
                return match by_id {
                    true => (axum::http::StatusCode::NOT_FOUND, "{}".to_string()),
                    false => ok(json!([])),
                };
            };
            if by_id {
                return ok(container);
            }
            container["State"] = json!("running");
            container["Labels"] = json!({ COMPOSE_PROJECT: "crm", COMPOSE_SERVICE: "web" });
            ok(json!([container]))
        }

        /// Puts the gateway's side of the app's network on this interface.
        fn interface(&self, name: &str, index: &str) {
            let root = self.root.path();
            std::fs::create_dir_all(root.join("proc/net")).unwrap();
            let device = root.join("sys/class/net").join(name);
            std::fs::create_dir_all(&device).unwrap();
            std::fs::write(device.join("ifindex"), format!("{index}\n")).unwrap();
            std::fs::write(device.join("address"), "02:42:0a:d5:00:03\n").unwrap();
            std::fs::write(root.join("proc/net/route"), route(name, CRM, 28)).unwrap();
        }

        fn no_way_there(&self) {
            std::fs::write(self.root.path().join("proc/net/route"), "").unwrap();
        }

        fn app(&self, network: AppNetwork) -> Arc<AppAddress> {
            let url = format!("tcp://127.0.0.1:{}", self.port);
            let docker = Docker::connect_with_http(&url, 120, bollard::API_DEFAULT_VERSION);
            Arc::new(AppAddress {
                docker: Some(docker.unwrap()),
                gateway: "gateway".into(),
                owner: Owner::Stack {
                    project: "crm".into(),
                    service: "web".into(),
                },
                network,
                root: self.root.path().into(),
            })
        }

        fn own(&self) -> Arc<AppAddress> {
            self.app(AppNetwork::Own("amoeba-app-crm".into()))
        }

        fn shared(&self) -> Arc<AppAddress> {
            self.app(AppNetwork::Shared("amoeba-net".into()))
        }

        fn silent(&self) {
            *self.delay.lock().unwrap() = Duration::from_secs(60);
        }

        fn asked(&self) -> u32 {
            *self.asked.lock().unwrap()
        }
    }

    /// `/proc/net/route` with a default route and one to `ip`'s network.
    fn route(name: &str, ip: &str, width: u32) -> String {
        let mask = u32::MAX << (32 - width);
        let ip: Ipv4Addr = ip.parse().unwrap();
        let hex = |n: u32| format!("{:08X}", u32::from_ne_bytes(n.to_be_bytes()));
        format!(
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
             eth0\t00000000\t{}\t0003\t0\t0\t0\t00000000\t0\t0\t0\n\
             {name}\t{}\t00000000\t0001\t0\t0\t0\t{}\t0\t0\t0\n",
            hex(0x0a63_0001),
            hex(u32::from(ip) & mask),
            hex(mask),
        )
    }

    async fn timed(
        app: &Arc<AppAddress>,
        memory: &Arc<AddressMemory>,
        since: Since,
    ) -> (Held, Duration) {
        let began = Instant::now();
        (app.holds(memory, CRM, since).await, began.elapsed())
    }

    /// The answers to `n` requests that come at the same time.
    async fn together(
        n: usize,
        app: &Arc<AppAddress>,
        memory: &Arc<AddressMemory>,
        since: Since,
    ) -> Vec<Held> {
        let all = (0..n).map(|_| app.holds(memory, CRM, since));
        futures_util::future::join_all(all).await
    }

    const MOMENT: Duration = Duration::from_millis(150);

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#Docker's answer counts for a second]]
    #[tokio::test]
    async fn an_answer_counts_for_one_second() {
        let engine = Engine::start().await;
        for app in [engine.own(), engine.shared()] {
            let memory = Arc::default();
            assert_eq!(app.holds(&memory, CRM, Since::Now).await, Held::Yes);
            let before = engine.asked();
            for _ in 0..50 {
                let held = app.holds(&memory, CRM, Since::Recently).await;
                assert_eq!(held, Held::Yes);
            }
            assert_eq!(engine.asked(), before, "within the second");
            let other = app.holds(&memory, "10.213.0.9", Since::Recently).await;
            assert_eq!(other, Held::No, "an answer is about one address");
            assert_eq!(app.holds(&memory, CRM, Since::Recently).await, Held::Yes);

            assert_eq!(app.holds(&memory, CRM, Since::Now).await, Held::Yes);
            let before = engine.asked();
            tokio::time::sleep(REMEMBER).await;
            assert_eq!(app.holds(&memory, CRM, Since::Recently).await, Held::Yes);
            assert_eq!(engine.asked(), before + 1, "after the second");

            // The container goes: noticed once the second is over.
            let gone = engine.container.lock().unwrap().take();
            assert_eq!(app.holds(&memory, CRM, Since::Now).await, Held::No);
            let next = app.holds(&memory, CRM, Since::Recently).await;
            assert_eq!(next, Held::No);
            *engine.container.lock().unwrap() = gone;
        }
    }

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#An old address is not used]]
    #[tokio::test]
    async fn an_address_is_that_of_the_running_container() {
        for change in [
            json!({ "State": { "Running": false } }),
            json!({ "State": { "Running": true, "Restarting": true } }),
            json!({ "NetworkSettings": { "Networks": {
                "amoeba-app-crm": { "IPAddress": "10.213.0.9" }
            } } }),
        ] {
            let engine = Engine::start().await;
            let (app, memory) = (engine.own(), Arc::default());
            assert_eq!(app.holds(&memory, CRM, Since::Now).await, Held::Yes);
            for (key, value) in change.as_object().unwrap() {
                engine.container.lock().unwrap().as_mut().unwrap()[key] = value.clone();
            }
            let held = app.holds(&memory, CRM, Since::Now).await;
            assert_eq!(held, Held::No, "{change}");
        }
    }

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#Requests share one question]]
    #[tokio::test]
    async fn requests_that_come_together_ask_docker_once() {
        let engine = Engine::start().await;
        let app = engine.shared();
        let memory = Arc::default();
        assert_eq!(app.holds(&memory, CRM, Since::Now).await, Held::Yes);
        tokio::time::sleep(REMEMBER).await;
        *engine.delay.lock().unwrap() = Duration::from_millis(100);

        let before = engine.asked();
        let held = together(50, &app, &memory, Since::Recently).await;
        assert_eq!(held, [Held::Yes; 50]);
        assert_eq!(engine.asked(), before + 1);

        // Nobody may use the answer to a question from before it came, so
        // sockets opened together take the running one and at most one more.
        let before = engine.asked();
        let held = together(50, &app, &memory, Since::Now).await;
        assert_eq!(held, [Held::Yes; 50]);
        assert!(engine.asked() <= before + 2, "{}", engine.asked() - before);

        // A slow answer is as old as its question.
        *engine.delay.lock().unwrap() = Duration::from_millis(700);
        assert_eq!(app.holds(&memory, CRM, Since::Now).await, Held::Yes);
        *engine.delay.lock().unwrap() = Duration::from_millis(100);
        tokio::time::sleep(Duration::from_millis(400)).await;
        let before = engine.asked();
        let held = app.holds(&memory, CRM, Since::Recently).await;
        assert_eq!((held, engine.asked()), (Held::Yes, before + 1));

        // The one who asked goes away; the answer is kept. By the end the
        // answers from before have expired.
        tokio::time::sleep(Duration::from_millis(900)).await;
        let before = engine.asked();
        let leaving = app.holds(&memory, CRM, Since::Now);
        let left = tokio::time::timeout(Duration::from_millis(20), leaving).await;
        assert!(left.is_err());
        tokio::time::sleep(Duration::from_millis(200)).await;
        let next = app.holds(&memory, CRM, Since::Recently).await;
        assert_eq!((next, engine.asked()), (Held::Yes, before + 1));
    }

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#When Docker does not answer]]
    #[tokio::test]
    async fn only_an_app_on_its_own_network_goes_on_without_docker() {
        let engine = Engine::start().await;
        let (own, shared) = (engine.own(), engine.shared());
        let (at_own, at_shared) = (Arc::default(), Arc::default());
        assert_eq!(own.holds(&at_own, CRM, Since::Now).await, Held::Yes);
        assert_eq!(shared.holds(&at_shared, CRM, Since::Now).await, Held::Yes);
        tokio::time::sleep(REMEMBER).await;
        engine.silent();

        // The first request waits a little, the ones after it not at all, and
        // Docker gets no more than one question at a time.
        let before = engine.asked();
        let (held, took) = timed(&own, &at_own, Since::Recently).await;
        assert_eq!(held, Held::Yes);
        assert!(
            took >= OUTAGE_WAIT && took < OUTAGE_WAIT + MOMENT,
            "{took:?}"
        );
        for since in [Since::Recently, Since::Now] {
            let (held, took) = timed(&own, &at_own, since).await;
            assert_eq!(held, Held::Yes);
            assert!(took < MOMENT, "{took:?}");
        }
        // Nor do they leave anything behind that waits for Docker.
        let tasks = || {
            tokio::runtime::Handle::current()
                .metrics()
                .num_alive_tasks()
        };
        let waiting = tasks();
        let held = together(50, &own, &at_own, Since::Now).await;
        assert_eq!(held, [Held::Yes; 50]);
        assert_eq!(tasks(), waiting);
        assert_eq!(engine.asked(), before + 1);

        // On the shared network another app may have the address by now. All
        // who wait are told together.
        let began = Instant::now();
        let held = together(20, &shared, &at_shared, Since::Recently).await;
        assert_eq!(held, [Held::Unknown; 20]);
        assert!(began.elapsed() < ADDRESS_TIMEOUT + MOMENT * 2);
        let (held, took) = timed(&shared, &at_shared, Since::Recently).await;
        assert_eq!(held, Held::Unknown);
        assert!(took < MOMENT, "{took:?}");

        // The question to a silent Docker has ended; it is still not waited
        // for, and asked again.
        let before = engine.asked();
        tokio::time::sleep(REMEMBER).await;
        let (held, took) = timed(&own, &at_own, Since::Recently).await;
        assert_eq!(held, Held::Yes);
        assert!(took < MOMENT, "{took:?}");
        tokio::time::sleep(MOMENT).await;
        assert_eq!(engine.asked(), before + 1);

        // A yes from a Docker that is slow, not silent, counts as well.
        let slow = Arc::default();
        *engine.delay.lock().unwrap() = Duration::from_millis(400);
        assert_eq!(shared.holds(&slow, CRM, Since::Now).await, Held::Yes);
    }

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#When Docker does not answer#Docker answers again]]
    #[tokio::test]
    async fn what_docker_says_after_an_outage_counts() {
        let engine = Engine::start().await;
        let app = engine.own();
        let memory = Arc::default();
        assert_eq!(app.holds(&memory, CRM, Since::Now).await, Held::Yes);
        // Gone, but the answer comes too late for the request.
        *engine.container.lock().unwrap() = None;
        *engine.delay.lock().unwrap() = Duration::from_millis(500);
        assert_eq!(app.holds(&memory, CRM, Since::Now).await, Held::Yes);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(app.holds(&memory, CRM, Since::Recently).await, Held::No);
        engine.silent();
        let held = app.holds(&memory, CRM, Since::Now).await;
        assert_eq!(held, Held::Unknown, "the old address is not kept");
    }

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#When Docker does not answer#The gateway's interface changed]]
    #[tokio::test]
    async fn a_changed_interface_ends_what_was_remembered() {
        let engine = Engine::start().await;
        // Another index, another name, and no way there at all.
        let changes: [fn(&Engine); 3] = [
            |e| e.interface("eth1", "9"),
            |e| e.interface("eth2", "7"),
            Engine::no_way_there,
        ];
        for change in changes {
            engine.interface("eth1", "7");
            *engine.delay.lock().unwrap() = Duration::ZERO;
            let (app, memory) = (engine.own(), Arc::default());
            assert_eq!(app.holds(&memory, CRM, Since::Now).await, Held::Yes);
            engine.silent();
            assert_eq!(app.holds(&memory, CRM, Since::Recently).await, Held::Yes);
            change(&engine);
            let held = tokio::time::timeout(
                Duration::from_secs(1),
                app.holds(&memory, CRM, Since::Recently),
            );
            assert!(held.await.is_err(), "answered without Docker");
        }
        // Not known from the start: only Docker can say.
        *engine.delay.lock().unwrap() = Duration::ZERO;
        let (app, memory) = (engine.own(), Arc::default());
        assert_eq!(app.holds(&memory, CRM, Since::Now).await, Held::Yes);
        engine.silent();
        let held =
            tokio::time::timeout(Duration::from_secs(1), app.holds(&memory, CRM, Since::Now));
        assert!(held.await.is_err(), "answered without Docker");

        // With an answer from Docker the app is reached again.
        engine.interface("eth1", "9");
        *engine.delay.lock().unwrap() = Duration::ZERO;
        let (app, memory) = (engine.own(), Arc::default());
        assert_eq!(app.holds(&memory, CRM, Since::Recently).await, Held::Yes);
        engine.interface("eth1", "7");
        assert_eq!(app.holds(&memory, CRM, Since::Recently).await, Held::Yes);
        engine.silent();
        assert_eq!(app.holds(&memory, CRM, Since::Now).await, Held::Yes);
    }

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#When Docker does not answer#One look at the interface for many requests]]
    #[tokio::test]
    async fn a_reading_of_the_interface_counts_only_for_requests_from_before_it() {
        let engine = Engine::start().await;
        let (app, memory) = (engine.own(), AddressMemory::default());
        let came = Instant::now();
        let first = app.interface_since(&memory, CRM, came);
        assert_eq!(first, app.interface_to(CRM));
        assert!(first.is_some());

        engine.interface("eth1", "9");
        assert_eq!(app.interface_since(&memory, CRM, came), first, "shared");
        assert_eq!(app.interface_since(&memory, "10.9.0.1", came), None);

        let second = app.interface_since(&memory, CRM, Instant::now());
        assert_ne!(second, first, "a later request looks again");
        assert_eq!(second, app.interface_to(CRM));
    }

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#When Docker does not answer#Someone else on the network]]
    #[tokio::test]
    async fn the_last_address_needs_a_network_without_strangers() {
        for (on, held) in [
            (vec!["web"], Held::Yes),
            (vec!["web", "intruder"], Held::Unknown),
        ] {
            let engine = Engine::start().await;
            *engine.on_network.lock().unwrap() = on;
            let (app, memory) = (engine.own(), Arc::default());
            assert_eq!(app.holds(&memory, CRM, Since::Now).await, Held::Yes);
            engine.silent();
            assert_eq!(app.holds(&memory, CRM, Since::Now).await, held);
        }
    }

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#When Docker does not answer#A start or stop]]
    #[tokio::test]
    async fn nothing_is_kept_past_a_start_or_stop() {
        let engine = Engine::start().await;
        let runtime = crate::lifecycle::container::ServiceRuntimeState::new();
        let app = engine.own();
        let memory = runtime.address_memory();
        assert_eq!(app.holds(memory, CRM, Since::Now).await, Held::Yes);
        // A question from before the stop is answered after it.
        *engine.delay.lock().unwrap() = Duration::from_millis(400);
        let before = app.holds(memory, CRM, Since::Now);
        let stop = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            runtime.mark_stopped();
        };
        tokio::join!(before, stop);
        tokio::time::sleep(Duration::from_millis(400)).await;
        engine.silent();
        let held = tokio::time::timeout(
            Duration::from_secs(1),
            app.holds(memory, CRM, Since::Recently),
        );
        assert!(held.await.is_err(), "answered without Docker");
    }

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#Another configuration]]
    #[tokio::test]
    async fn an_answer_is_about_one_configuration() {
        let engine = Engine::start().await;
        let memory = Arc::default();
        let own = engine.own();
        assert_eq!(own.holds(&memory, CRM, Since::Now).await, Held::Yes);
        // The same app after a reload that gave it another project.
        let mut other = Arc::into_inner(engine.own()).unwrap();
        other.owner = Owner::Stack {
            project: "crm2".into(),
            service: "web".into(),
        };
        let held = Arc::new(other).holds(&memory, CRM, Since::Recently).await;
        assert_eq!(held, Held::No);
    }

    // @lat: [[gateway#Gateway is the only way in#Apps are reached by address#When Docker does not answer#Which interface it is]]
    #[test]
    fn the_interface_is_the_one_with_the_narrowest_network() {
        let ip: Ipv4Addr = CRM.parse().unwrap();
        let narrow = route("eth5", CRM, 28);
        let wide = route("eth3", CRM, 16);
        let both = format!("{wide}{}", narrow.lines().last().unwrap());
        assert_eq!(interface_in(&both, ip).as_deref(), Some("eth5"));
        assert_eq!(interface_in(&wide, ip).as_deref(), Some("eth3"));
        // The default route leads elsewhere: not the app's network.
        assert_eq!(interface_in(&route("eth5", "10.9.0.1", 28), ip), None);
    }
}
