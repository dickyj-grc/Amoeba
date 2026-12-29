//! Which Docker networks an app may join (`sandbox.networks`) and which names
//! it may take, IN-PROCESS.
//!
//! The gateway starts apps against a FAKE Docker: an Engine API on `tcp://`
//! that keeps containers and networks in memory, and a `docker` CLI first on
//! `PATH` that logs what it is asked. Nothing here is a real container. The
//! environment is process-wide, so every test shares the one fake and uses
//! app names of its own.

use amoeba::apps::manager::AppManager;
use amoeba::apps::schema::InstallValues;
use amoeba::auth::jwt::local_engine;
use amoeba::auth::middleware::{require_deploy_access, unified_auth_middleware};
use amoeba::routing::apps_admin::install_app;
use amoeba::state::AppState;
use axum::{
    Json, Router,
    body::to_bytes,
    extract::Request,
    http::StatusCode,
    middleware::from_fn_with_state,
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// The gateway's container and its compose project.
const GATEWAY: &str = "gw";
const GATEWAY_ID: &str = "9a7e0c4d5e6f";
const GATEWAY_PROJECT: &str = "acme-gw";
/// Where the gateway meets its socket proxy. No label names Amoeba on it.
const DOCKER_API: &str = "acme-gw_docker-api";

#[derive(Default)]
struct Container {
    id: String,
    labels: Value,
    running: bool,
    networks: BTreeSet<String>,
}

#[derive(Default)]
struct World {
    containers: BTreeMap<String, Container>,
    /// Name to (id, labels).
    networks: BTreeMap<String, (String, Value)>,
    calls: Vec<String>,
}

impl World {
    fn network(&mut self, name: &str, id: &str, labels: Value) {
        self.networks.insert(name.into(), (id.into(), labels));
    }

    /// A container an earlier version started and left running.
    fn running(&mut self, name: &str, networks: &[&str]) {
        self.containers.insert(
            name.into(),
            Container {
                id: format!("id-of-{name}"),
                labels: json!({"amoeba.spec": "from-an-earlier-version"}),
                running: true,
                networks: networks.iter().map(|n| n.to_string()).collect(),
            },
        );
    }

    /// One that Docker Compose made, as it does Amoeba's own.
    fn composed(&mut self, name: &str, id: &str, networks: &[&str]) {
        self.running(name, networks);
        let container = self.containers.get_mut(name).unwrap();
        container.id = id.into();
        container.labels = json!({"com.docker.compose.project": GATEWAY_PROJECT});
    }

    /// The container Docker takes `asked` for: a name, or the start of an id.
    fn container(&self, asked: &str) -> String {
        if self.containers.contains_key(asked) {
            return asked.into();
        }
        let by_id = self
            .containers
            .iter()
            .find(|(_, c)| c.id.starts_with(asked));
        by_id.map_or(asked, |(name, _)| name).to_string()
    }

    /// As Docker does: the whole id, then the name, then the start of an id.
    fn resolve(&self, asked: &str) -> Option<String> {
        let by = |f: &dyn Fn(&str, &str) -> bool| {
            self.networks
                .iter()
                .find(|(name, (id, _))| f(name, id))
                .map(|(name, _)| name.clone())
        };
        by(&|_, id| id == asked)
            .or_else(|| by(&|name, _| name == asked))
            .or_else(|| by(&|_, id| id.starts_with(asked)))
    }

    fn answer(&mut self, call: &str, query: &str, body: &Value) -> Response {
        let ok = |v: Value| (StatusCode::OK, Json(v)).into_response();
        let missing =
            || (StatusCode::NOT_FOUND, Json(json!({"message": "no such"}))).into_response();
        let done = || StatusCode::NO_CONTENT.into_response();
        let parts: Vec<&str> = call.split([' ', '/']).filter(|p| !p.is_empty()).collect();
        match parts[..] {
            ["GET", "networks"] => ok(json!([])),
            ["POST", "networks", "create"] => {
                let name = body["Name"].as_str().unwrap().to_string();
                let id = format!("id-of-{name}");
                self.network(&name, &id, body["Labels"].clone());
                (StatusCode::CREATED, Json(json!({"Id": id, "Warning": ""}))).into_response()
            }
            ["GET", "networks", asked] => match self.resolve(asked) {
                Some(name) => {
                    let (id, labels) = &self.networks[&name];
                    ok(json!({"Name": name, "Id": id, "Labels": labels, "Internal": true}))
                }
                None => missing(),
            },
            ["POST", "networks", asked, "connect"] => {
                let name = self.resolve(asked);
                let container = body["Container"].as_str().unwrap_or_default();
                match (name, self.containers.get_mut(container)) {
                    (Some(name), Some(c)) => {
                        c.networks.insert(name);
                        ok(json!({}))
                    }
                    _ => missing(),
                }
            }
            ["POST", "containers", "create"] => {
                let name = query.split("name=").nth(1).unwrap();
                let name = name.split('&').next().unwrap();
                let network = body["HostConfig"]["NetworkMode"].as_str().unwrap();
                self.containers.insert(
                    name.into(),
                    Container {
                        id: format!("id-of-{name}"),
                        labels: body["Labels"].clone(),
                        running: false,
                        networks: BTreeSet::from([network.to_string()]),
                    },
                );
                (
                    StatusCode::CREATED,
                    Json(json!({"Id": name, "Warnings": []})),
                )
                    .into_response()
            }
            ["GET", "containers", name, "json"] => match self.containers.get(&self.container(name))
            {
                Some(c) => {
                    let networks: serde_json::Map<String, Value> =
                        c.networks.iter().map(|n| (n.clone(), json!({}))).collect();
                    ok(json!({
                        "Id": c.id,
                        "Name": format!("/{}", self.container(name)),
                        "Config": {"Labels": c.labels},
                        "State": {"Running": c.running},
                        "NetworkSettings": {"Networks": networks}
                    }))
                }
                None => missing(),
            },
            ["POST", "containers", name, what] => {
                match self.containers.get_mut(&self.container(name)) {
                    Some(c) => {
                        c.running = what == "start";
                        done()
                    }
                    None => missing(),
                }
            }
            ["DELETE", "containers", name] => {
                self.containers.remove(&self.container(name));
                done()
            }
            _ => ok(json!({})),
        }
    }
}

struct Fake {
    world: Mutex<World>,
    cli_log: PathBuf,
    gateway_log: Mutex<Vec<u8>>,
}

struct LogWriter;

impl std::io::Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        FAKE.get()
            .unwrap()
            .gateway_log
            .lock()
            .unwrap()
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

static FAKE: OnceLock<Fake> = OnceLock::new();

/// The one fake Docker of this test binary, on a thread of its own because
/// each test's runtime ends with the test.
fn fake() -> &'static Fake {
    static READY: OnceLock<()> = OnceLock::new();
    let fake = FAKE.get_or_init(|| {
        let mut world = World::default();
        world.network("amoeba-net", "aa01", json!({}));
        world.network(DOCKER_API, "aa02", json!({}));
        world.composed(GATEWAY, GATEWAY_ID, &["amoeba-net", DOCKER_API]);
        world.composed("amoeba-caddy", "ca11ab1e", &["amoeba-net"]);
        let dir = tempfile::tempdir().unwrap().keep();
        Fake {
            world: Mutex::new(world),
            cli_log: dir.join("cli.log"),
            gateway_log: Mutex::default(),
        }
    });
    READY.get_or_init(|| {
        let dir = fake.cli_log.parent().unwrap();
        let script = dir.join("docker");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
echo "$*" >> {log}
case "$*" in
  inspect*com.docker.compose.project*" {GATEWAY}") echo /{GATEWAY} {GATEWAY_PROJECT} ;;
  inspect*) exit 1 ;;
  "image inspect gone"*) exit 1 ;;
  "pull gone"*) echo denied >&2; exit 1 ;;
  "ps "*config_files=*) echo own-container ;;
esac
exit 0
"#,
                log = fake.cli_log.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let app = Router::new().fallback(|req: Request| async move {
                    let method = req.method().to_string();
                    let path = req.uri().path().to_string();
                    let query = req.uri().query().unwrap_or_default().to_string();
                    let body = to_bytes(req.into_body(), 1 << 20).await.unwrap();
                    let body = serde_json::from_slice(&body).unwrap_or_default();
                    let mut world = world();
                    let call = format!("{method} {path}");
                    world.calls.push(call.clone());
                    world.answer(&call, &query, &body)
                });
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                axum::serve(listener, app).await.unwrap();
            });
        });
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(|| LogWriter)
            .init();
        let path = std::env::var("PATH").unwrap_or_default();
        unsafe {
            std::env::set_var("PATH", format!("{}:{path}", dir.display()));
            std::env::set_var("DOCKER_HOST", format!("tcp://127.0.0.1:{port}"));
            std::env::set_var("AMOEBA_SELF_CONTAINER", GATEWAY);
            std::env::set_var("AMOEBA_READINESS_TIMEOUT_MS", "200");
            // An admin's mistakes too: all but `shop-db` must stay refused.
            std::env::set_var(
                "AMOEBA_APP_NETWORKS",
                format!(
                    "shop-db, {DOCKER_API},amoeba-net,amoeba-egress,amoeba-app-crm,\
                     oddly-named,shop_back,aa02"
                ),
            );
        }
    });
    fake
}

/// A test that failed while holding it must not fail the others.
fn world() -> MutexGuard<'static, World> {
    let world = &fake().world;
    world.lock().unwrap_or_else(|e| e.into_inner())
}

fn log() -> String {
    String::from_utf8(fake().gateway_log.lock().unwrap().clone()).unwrap()
}

fn cli_calls() -> Vec<String> {
    std::fs::read_to_string(&fake().cli_log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn image_app(name: &str, image: &str, networks: &[&str]) -> Value {
    json!({
        "placement": {"type": "vm", "ip": name, "port": 9, "cooldown_seconds": null},
        "container": {"image": image},
        "permissions": {"read": ["analyst"]},
        "sandbox": {"networks": networks}
    })
}

/// A catalog as an earlier version wrote it, not checked again by an install.
fn catalog(dir: &Path, services: Value) -> PathBuf {
    let path = dir.join("services.json");
    let machines = json!({"local": {"type": "vm", "drivers": ["docker"], "resources": {}}});
    let text = json!({"version": 1, "machines": machines, "services": services}).to_string();
    std::fs::write(&path, text).unwrap();
    path
}

/// A stack the way an install writes it.
fn stack_app(dir: &Path, name: &str) -> Value {
    let file = dir.join("stacks").join(name).join("compose.yaml");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(
        &file,
        "services: {web: {image: x, networks: [back]}}\nnetworks: {back: {}}\n",
    )
    .unwrap();
    json!({
        "placement": {"type": "vm", "primary_service": "web", "port": 9, "cooldown_seconds": null},
        "stack_spec": {"compose_file": file, "project_name": name},
        "permissions": {"read": ["analyst"]},
        "sandbox": {}
    })
}

/// Starts a gateway on `path`, which starts every app in it.
fn start_gateway(path: &Path) -> Arc<AppState> {
    // The gateway reads where Docker is when it starts.
    fake();
    AppState::new(
        path.to_str().unwrap(),
        "/nonexistent/users.json",
        Arc::new(local_engine("app-networks-test")),
        None,
    )
}

/// Waits until the gateway is done starting `app`; the error it ended with.
/// Nothing listens on the apps' port, so even a good start ends in one.
async fn start_error(state: &AppState, app: &str) -> String {
    let asked = Instant::now();
    loop {
        let snapshot = serde_json::to_value(&state.app_state_snapshots()[app]).unwrap();
        if snapshot["state"] == "error" {
            return snapshot["message"].as_str().unwrap_or_default().to_string();
        }
        assert!(
            asked.elapsed() < Duration::from_secs(20),
            "{app}: {snapshot}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn package(manifest: &str, compose: Option<&str>) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(&mut buf);
    let options: zip::write::FileOptions<()> = Default::default();
    for (name, text) in [("amoeba.yaml", Some(manifest)), ("compose.yaml", compose)] {
        if let Some(text) = text {
            zip.start_file(name, options).unwrap();
            std::io::Write::write_all(&mut zip, text.as_bytes()).unwrap();
        }
    }
    zip.finish().unwrap();
    buf.into_inner()
}

async fn install(
    manager: &AppManager,
    manifest: &str,
    compose: Option<&str>,
) -> Result<(), String> {
    manager
        .install(&package(manifest, compose), InstallValues::default())
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn image_manifest(name: &str, network: &str) -> String {
    format!(
        "api_version: v1\nname: {name}\napp: {{type: image, image: x}}\nplacement: {{port: 80}}\n\
         sandbox: {{networks: [{network}]}}\n"
    )
}

fn compose_manifest(name: &str) -> String {
    format!(
        "api_version: v1\nname: {name}\napp: {{type: compose, compose_file: compose.yaml, \
         primary_service: web}}\nplacement: {{port: 80}}\n"
    )
}

/// Networks of Amoeba and of other apps, each found another way. Every one
/// but the last is also on the admin's list.
fn taken_networks() -> [(&'static str, &'static str, &'static str); 8] {
    let mut world = world();
    world.network("amoeba-app-crm", "c0ffee01", json!({"amoeba.app": "crm"}));
    world.network("amoeba-egress", "aa03", json!({}));
    world.network("oddly-named", "aa04", json!({"amoeba.app": "crm"}));
    let shop = json!({"com.docker.compose.project": "shop"});
    world.network("shop_back", "aa05", shop);
    [
        ("evil-crm", "amoeba-app-crm", "amoeba-app-crm"),
        ("evil-shared", "amoeba-net", "amoeba-net"),
        ("evil-egress", "amoeba-egress", "amoeba-egress"),
        ("evil-label", "oddly-named", "oddly-named"),
        ("evil-docker", DOCKER_API, DOCKER_API),
        ("evil-stack", "shop_back", "shop_back"),
        // Docker also takes the start of a network's id.
        ("evil-id", "c0ffee", "amoeba-app-crm"),
        // Without a label, only the name Docker answers with tells.
        ("evil-id-2", "aa03", "amoeba-egress"),
    ]
}

// @lat: [[gateway#Gateway is the only way in#Networks an app may join#An installed app on a taken network is stopped]]
#[tokio::test(flavor = "multi_thread")]
async fn an_installed_app_on_a_taken_network_is_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let taken = taken_networks();
    let mut services = serde_json::Map::new();
    services.insert("shop".into(), stack_app(dir.path(), "shop"));
    for (app, asked, network) in taken {
        // Its image cannot be pulled any more, which must not save it.
        services.insert(app.into(), image_app(app, "gone", &[asked]));
        world().running(app, &[network]);
    }
    let state = start_gateway(&catalog(dir.path(), services.into()));
    let mut wrong = Vec::new();
    for (app, asked, _) in taken {
        let error = start_error(&state, app).await;
        if world().containers[app].running || !error.contains(&format!("'{asked}'")) {
            wrong.push(format!("{app}: {error}"));
        }
    }
    assert!(wrong.is_empty(), "still on another's network: {wrong:#?}");

    // Nor does a request start it again.
    for (app, ..) in taken {
        let driver = state.drivers.load().get(app).cloned().unwrap();
        assert!(
            driver.ensure_started(&Default::default()).await.is_err(),
            "{app}"
        );
        assert!(!world().containers[app].running);
    }
}

// @lat: [[gateway#Gateway is the only way in#Networks an app may join#Installs join registered networks only]]
#[tokio::test(flavor = "multi_thread")]
async fn an_install_may_name_only_registered_networks() {
    let dir = tempfile::tempdir().unwrap();
    let shop = stack_app(dir.path(), "shop");
    let manager = AppManager::new(catalog(dir.path(), json!({"shop": shop})));
    let mut wrong = Vec::new();
    for (app, asked, _) in taken_networks() {
        match install(&manager, &image_manifest(app, asked), None).await {
            Err(error) if error.contains(&format!("'{asked}'")) => {}
            other => wrong.push(format!("{asked}: {other:?}")),
        }
    }
    assert!(
        wrong.is_empty(),
        "installed on another's network: {wrong:#?}"
    );

    // One nobody registered: the error says what an admin has to do.
    let error = install(&manager, &image_manifest("reports", "hr-db"), None).await;
    let error = error.expect_err("hr-db");
    assert!(error.contains("'hr-db'"), "{error}");
    assert!(error.contains("AMOEBA_APP_NETWORKS"), "{error}");
    assert!(!error.contains("shop-db"), "names what others use: {error}");
    let installed = manager.list_installed().unwrap();
    assert_eq!(installed, ["shop"], "nothing written");

    install(&manager, &image_manifest("reports", "shop-db"), None)
        .await
        .unwrap();
}

// @lat: [[gateway#Gateway is the only way in#Networks an app may join#A registered network works]]
#[tokio::test(flavor = "multi_thread")]
async fn an_app_joins_a_registered_network() {
    world().network("shop-db", "db01", json!({}));
    let dir = tempfile::tempdir().unwrap();
    let app = image_app("orders", "x", &["shop-db"]);
    let state = start_gateway(&catalog(dir.path(), json!({"orders": app})));
    start_error(&state, "orders").await;
    let world = world();
    let orders = &world.containers["orders"];
    assert!(orders.running);
    let networks: Vec<&str> = orders.networks.iter().map(String::as_str).collect();
    assert_eq!(networks, ["amoeba-app-orders", "shop-db"]);
    // By id: another network cannot take the name after the check.
    let joined = "POST /networks/db01/connect".to_string();
    assert!(world.calls.contains(&joined));
    assert!(!log().contains("'shop-db'"), "no warning");
}

// @lat: [[gateway#Gateway is the only way in#Networks an app may join#An installed app keeps an unregistered network]]
#[tokio::test(flavor = "multi_thread")]
async fn an_installed_app_keeps_its_unregistered_database_network() {
    world().network("old-db", "db02", json!({}));
    let dir = tempfile::tempdir().unwrap();
    let app = image_app("ledger-app", "x", &["old-db"]);
    let path = catalog(dir.path(), json!({"ledger-app": app}));
    start_error(&start_gateway(&path), "ledger-app").await;

    // The gateway restarts: the same container goes on running.
    start_error(&start_gateway(&path), "ledger-app").await;
    let world = world();
    assert!(world.containers["ledger-app"].running);
    assert!(world.containers["ledger-app"].networks.contains("old-db"));
    let touched = |what: &str| {
        let call = format!("/containers/ledger-app{what}");
        world.calls.iter().filter(|c| c.ends_with(&call)).count()
    };
    assert_eq!(touched("/stop") + touched(""), 0, "stopped or removed");
    drop(world);
    let log = log();
    let warning = log
        .lines()
        .find(|l| l.contains("WARN") && l.contains("'old-db'"))
        .expect("a warning");
    assert!(warning.contains("ledger-app"), "{warning}");
    assert!(warning.contains("AMOEBA_APP_NETWORKS"), "{warning}");
}

// @lat: [[gateway#Gateway is the only way in#Networks an app may join#Other apps start as before]]
#[tokio::test(flavor = "multi_thread")]
async fn an_app_without_networks_starts_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let path = catalog(dir.path(), json!({"plain": image_app("plain", "x", &[])}));
    let error = start_error(&start_gateway(&path), "plain").await;
    let world = world();
    let calls: Vec<&str> = world
        .calls
        .iter()
        .map(String::as_str)
        .filter(|c| c.contains("plain"))
        .collect();
    let (start, after) = calls.split_at(4);
    assert_eq!(
        start,
        [
            "GET /containers/plain/json",
            "GET /networks/amoeba-app-plain",
            "POST /networks/amoeba-app-plain/connect",
            "POST /containers/plain/start",
        ],
        "{error}"
    );
    // Then the gateway only asks for the app's address.
    assert!(after.iter().all(|c| *c == "GET /containers/plain/json"));
}

// @lat: [[gateway#Gateway is the only way in#Networks an app may join#No stack takes the gateway's project]]
#[tokio::test(flavor = "multi_thread")]
async fn no_stack_is_named_like_the_gateways_project() {
    fake();
    let dir = tempfile::tempdir().unwrap();
    // As an earlier version installed them.
    let names = ["amoeba", GATEWAY_PROJECT];
    let services: HashMap<&str, Value> = names
        .into_iter()
        .map(|n| (n, stack_app(dir.path(), n)))
        .collect();
    let path = catalog(dir.path(), json!(services));
    let state = start_gateway(&path);
    let manager = AppManager::new(&path);
    for name in names {
        let error = start_error(&state, name).await;
        let filter = format!(
            "label=com.docker.compose.project.config_files={}",
            dir.path()
                .join("stacks")
                .join(name)
                .join("compose.yaml")
                .display()
        );
        assert!(
            cli_calls()
                .iter()
                .any(|c| c.starts_with("ps ") && c.contains(&filter)),
            "{name}: {error}"
        );
        assert!(cli_calls().contains(&"stop own-container".to_string()));
        manager.uninstall(name).await.unwrap();
        assert!(cli_calls().contains(&"rm -f -v own-container".to_string()));
        // Compose would take the whole project: the gateway with it.
        let project = format!("-p {name} ");
        let calls = cli_calls();
        let whole = calls.iter().find(|c| c.contains(&project));
        assert_eq!(whole, None);
    }

    // A stack an admin wrote by hand is theirs to name.
    let mut own = stack_app(dir.path(), "by-hand");
    let file = dir.path().join("mine.yaml");
    own["stack_spec"] = json!({"compose_file": file, "project_name": GATEWAY_PROJECT});
    let hand = tempfile::tempdir().unwrap();
    let state = start_gateway(&catalog(hand.path(), json!({"by-hand": own})));
    start_error(&state, "by-hand").await;
    let up = format!("-p {GATEWAY_PROJECT} up -d");
    assert!(cli_calls().iter().any(|c| c.ends_with(&up)));

    let compose =
        "services: {web: {image: x, networks: [docker-api]}}\nnetworks: {docker-api: {}}\n";
    for name in ["amoeba", "Amoeba", GATEWAY_PROJECT, "amoeba-app-x"] {
        let error = install(&manager, &compose_manifest(name), Some(compose)).await;
        let error = error.expect_err(name);
        assert!(error.contains(&format!("'{name}'")), "{error}");
    }
    install(&manager, &compose_manifest("web-shop"), Some(compose))
        .await
        .unwrap();
}

/// Still there and running, as it was before the test.
fn untouched(container: &str) -> bool {
    let world = world();
    let found = world.containers.get(container);
    found.is_some_and(|c| c.running && !c.id.starts_with("id-of-"))
}

// @lat: [[gateway#Gateway is the only way in#Names only Amoeba uses#An app never removes Amoeba's containers]]
#[tokio::test(flavor = "multi_thread")]
async fn an_installed_app_never_removes_amoebas_containers() {
    let dir = tempfile::tempdir().unwrap();
    // The last is no container's name, but the start of the gateway's id.
    let names = [GATEWAY, "amoeba-caddy", &GATEWAY_ID[..4]];
    let services: HashMap<&str, Value> = names
        .into_iter()
        .map(|n| (n, image_app(n, "x", &[])))
        .collect();
    let path = catalog(dir.path(), json!(services));
    let state = start_gateway(&path);
    let mut wrong = Vec::new();
    let mut check = |when: String| {
        for container in [GATEWAY, "amoeba-caddy"] {
            if !untouched(container) {
                wrong.push(format!("{container} after {when}"));
            }
        }
    };
    for name in names {
        let error = start_error(&state, name).await;
        check(format!("'{name}' started: {error}"));
        let driver = state.drivers.load().get(name).cloned().unwrap();
        let _ = driver.stop().await;
        check(format!("'{name}' went idle"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    // By an id's start another app's container was found; now it has its own.
    assert!(world().containers.contains_key(&GATEWAY_ID[..4]));

    // Uninstalled without ever having had a container.
    let path = catalog(
        dir.path(),
        json!({GATEWAY: image_app(GATEWAY, "x", &[]), "9a7": image_app("9a7", "x", &[])}),
    );
    let docker = bollard::Docker::connect_with_defaults().ok();
    let services = amoeba::config::watcher::load_catalog(path.to_str().unwrap()).unwrap();
    let drivers = amoeba::lifecycle::driver::build_all(&services, dir.path(), docker);
    drivers["9a7"].stop().await.unwrap();
    assert!(untouched(GATEWAY), "stopped by the start of its id");
    let manager = AppManager::new(&path);
    for name in [GATEWAY, "9a7"] {
        manager.uninstall(name).await.unwrap();
        let removed = format!("rm -f -v {name}");
        assert!(!cli_calls().contains(&removed), "{removed}");
    }
    assert!(manager.list_installed().unwrap().is_empty());
}

// @lat: [[security-classes#Taking the name of an Amoeba container]]
#[tokio::test(flavor = "multi_thread")]
async fn a_deployer_cannot_take_a_name_amoeba_uses() {
    let dir = tempfile::tempdir().unwrap();
    let state = start_gateway(&catalog(dir.path(), json!({})));
    let app = Router::new()
        .route("/admin/apps", post(install_app))
        .route_layer(from_fn_with_state(state.clone(), require_deploy_access))
        .route_layer(from_fn_with_state(state.clone(), unified_auth_middleware))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let deployer = local_engine("app-networks-test")
        .issue_token(
            "dana",
            Some("acme"),
            &["deployer".to_string()],
            Duration::from_secs(600),
        )
        .unwrap();
    let send = async |package: Vec<u8>| {
        let part = reqwest::multipart::Part::bytes(package).file_name("app.zip");
        let res = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/admin/apps"))
            .bearer_auth(&deployer)
            .multipart(reqwest::multipart::Form::new().part("package", part))
            .send()
            .await
            .unwrap();
        (res.status().as_u16(), res.text().await.unwrap())
    };
    let mut wrong = Vec::new();

    // The gateway's container has a name of its own here: only Docker knows it.
    let image = |name: &str| {
        package(
            &format!(
                "api_version: v1\nname: {name}\napp: {{type: image, image: x}}\nplacement: {{port: 80}}\n"
            ),
            None,
        )
    };
    let (status, body) = send(image(GATEWAY)).await;
    if status == 201 {
        start_error(&state, GATEWAY).await;
        wrong.push(format!(
            "image app '{GATEWAY}' installed; gateway still there: {}",
            untouched(GATEWAY)
        ));
    }
    assert!(status == 201 || body.contains(GATEWAY), "{body}");
    for name in [
        "amoeba",
        "amoeba-orchestrator",
        "socket-proxy",
        "Socket-Proxy",
    ] {
        let (status, body) = send(image(name)).await;
        if status != 400 || !body.contains(&format!("'{name}'")) {
            wrong.push(format!("image app '{name}': {status} {body:.90}"));
        }
    }

    let stack = |name: &str, service: &str, setting: &str| {
        let compose =
            format!("services: {{{service}: {{image: x, {setting}}}}}\nnetworks: {{back: {{}}}}\n");
        let manifest = compose_manifest(name).replace(
            "primary_service: web",
            &format!("primary_service: {service}"),
        );
        package(&manifest, Some(&compose))
    };
    for (i, (service, setting)) in [
        ("socket-proxy", "init: true"),
        ("orchestrator", "init: true"),
        (GATEWAY, "init: true"),
        ("web", "container_name: amoeba-socket-proxy"),
        ("web", "hostname: socket-proxy"),
        ("web", "networks: {back: {aliases: [ok, Socket-Proxy.]}}"),
        ("web", "networks: {back: {aliases: [gw]}}"),
        ("web", "container_name: \"${WHO}\""),
        ("web", "hostname: \"${WHO}\""),
        ("web", "networks: {back: {aliases: [\"${WHO}\"]}}"),
    ]
    .into_iter()
    .enumerate()
    {
        let (status, body) = send(stack(&format!("taker-{i}"), service, setting)).await;
        if status != 400 || !body.contains(&format!("compose service '{service}'")) {
            wrong.push(format!("compose '{service}', {setting}: {status}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert!(untouched(GATEWAY));

    // Names that only look alike stay free.
    let setting = "container_name: amoeba-echo, hostname: proxy, networks: {back: {aliases: [db]}}";
    let (status, body) = send(stack("alike", "socket", setting)).await;
    assert_eq!(status, 201, "{body}");
    let (status, body) = send(image("amoeba-skills")).await;
    assert_eq!(status, 201, "{body}");
}
