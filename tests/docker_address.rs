//! Where the gateway sends its Docker calls when `DOCKER_HOST` names a host,
//! as `docker-compose.hardened.yml` did, and an app uses that name too.
//!
//! Runs the REAL `amoeba` binary against a FAKE Docker Engine API that counts
//! what it is asked. `localhost` stands for `socket-proxy`: the point is
//! whether the gateway calls the name at all, not who answers it.

use amoeba::auth::jwt::local_engine;
use axum::{Json, Router, extract::Request, http::StatusCode};
use serde_json::json;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SECRET: &str = "0123456789abcdef0123456789abcdef";

struct Gateway {
    child: Child,
    dir: tempfile::TempDir,
    port: u16,
    docker_calls: Arc<Mutex<Vec<String>>>,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Gateway {
    /// A gateway that reaches Docker at `docker` and has two apps installed:
    /// `shop`, a stack with this compose file, and `plain`.
    async fn start(docker: &str, compose: &str) -> Self {
        let docker_calls = Arc::<Mutex<Vec<String>>>::default();
        let calls = docker_calls.clone();
        let engine = Router::new().fallback(move |req: Request| {
            let call = format!("{} {}", req.method(), req.uri().path());
            calls.lock().unwrap().push(call);
            async { (StatusCode::NOT_FOUND, Json(json!({"message": "no such"}))) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let docker_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, engine).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        // The CLI says where it would have gone.
        std::fs::write(
            at("docker"),
            format!(
                "#!/bin/sh\necho \"$DOCKER_HOST $*\" >> {}\ncase \"$1\" in compose) exit 1;; esac\n",
                at("cli.log").display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(at("docker"), std::fs::Permissions::from_mode(0o700)).unwrap();

        std::fs::create_dir_all(at("stacks/shop")).unwrap();
        std::fs::write(at("stacks/shop/compose.yaml"), compose).unwrap();
        let services = json!({
            "version": 1,
            "machines": {"local": {"type": "vm", "drivers": ["docker"], "resources": {}}},
            "services": {
                "shop": {
                    "placement": {"type": "vm", "primary_service": "web", "port": 9, "cooldown_seconds": null},
                    "stack_spec": {"compose_file": at("stacks/shop/compose.yaml"), "project_name": "shop"},
                    "permissions": {"read": ["analyst"]},
                    "sandbox": {}
                },
                "plain": {
                    "placement": {"type": "vm", "ip": "plain", "port": 9, "cooldown_seconds": null},
                    "container": {"image": "x"},
                    "permissions": {"read": ["analyst"]},
                    "sandbox": {}
                }
            }
        });
        std::fs::write(at("services.json"), services.to_string()).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        std::fs::write(
            at("config.toml"),
            format!(
                "[server]\nbind_addr = \"127.0.0.1:{port}\"\n\
                 [auth]\nmode = \"local_jwt\"\njwt_secret = \"{SECRET}\"\n\
                 users_file = \"{d}/users.json\"\nrevocation_file = \"{d}/revoked.json\"\n",
                d = dir.path().display()
            ),
        )
        .unwrap();
        let path = std::env::var("PATH").unwrap_or_default();
        let child = Command::new(env!("CARGO_BIN_EXE_amoeba"))
            .env("PATH", format!("{}:{path}", dir.path().display()))
            .env("AMOEBA_CONFIG", at("config.toml"))
            .env("AMOEBA_SERVICES_FILE", at("services.json"))
            .env("AMOEBA_READINESS_TIMEOUT_MS", "200")
            .env("AMOEBA_SELF_CONTAINER", "gw")
            .env_remove("AMOEBA_BOOTSTRAP")
            .env(
                "DOCKER_HOST",
                docker.replace("PORT", &docker_port.to_string()),
            )
            .stdout(std::fs::File::create(at("gateway.log")).unwrap())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let gateway = Self {
            child,
            dir,
            port,
            docker_calls,
        };
        let asked = Instant::now();
        while !(gateway.tried("shop").await && gateway.tried("plain").await) {
            assert!(
                asked.elapsed() < Duration::from_secs(20),
                "{}",
                gateway.log()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        gateway
    }

    fn admin(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let admin = ["admin".to_string()];
        let token = local_engine(SECRET)
            .issue_token("root", Some("acme"), &admin, Duration::from_secs(600))
            .unwrap();
        reqwest::Client::new()
            .request(method, format!("http://127.0.0.1:{}{path}", self.port))
            .bearer_auth(token)
    }

    /// Whether it is done trying to start `app`.
    async fn tried(&self, app: &str) -> bool {
        let status = self.admin(reqwest::Method::GET, &format!("/admin/apps/{app}"));
        let Ok(answer) = status.send().await else {
            return false;
        };
        let status: serde_json::Value = answer.json().await.unwrap_or_default();
        status["state"]["state"] == "error"
    }

    /// Installs an image app; the status of the answer.
    async fn install(&self, name: &str) -> u16 {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options: zip::write::FileOptions<()> = Default::default();
        zip.start_file("amoeba.yaml", options).unwrap();
        let manifest = format!(
            "api_version: v1\nname: {name}\napp: {{type: image, image: x}}\nplacement: {{port: 80}}\n"
        );
        std::io::Write::write_all(&mut zip, manifest.as_bytes()).unwrap();
        let part = reqwest::multipart::Part::bytes(zip.finish().unwrap().into_inner())
            .file_name("app.zip");
        let install = self
            .admin(reqwest::Method::POST, "/admin/apps")
            .multipart(reqwest::multipart::Form::new().part("package", part));
        install.send().await.unwrap().status().as_u16()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("gateway.log")).unwrap()
    }

    /// Everything sent to `host`, over the API or by the `docker` CLI.
    fn sent(&self, host: &str) -> Vec<String> {
        let cli = std::fs::read_to_string(self.dir.path().join("cli.log")).unwrap_or_default();
        let mut sent = self.docker_calls.lock().unwrap().clone();
        sent.extend(cli.lines().filter(|l| l.contains(host)).map(str::to_string));
        sent
    }
}

fn installed(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("services.json")).unwrap()
}

// @lat: [[gateway#Gateway is the only way in#Names only Amoeba uses#No Docker calls to a name an app uses]]
#[tokio::test(flavor = "multi_thread")]
async fn no_docker_call_goes_to_a_name_an_installed_app_uses() {
    let mut wrong = Vec::new();
    for compose in [
        "services: {localhost: {image: x}}",
        "services: {web: {image: x, container_name: LocalHost}}",
        "services: {web: {image: x, hostname: localhost}}",
        "services: {web: {image: x, networks: {back: {aliases: [localhost]}}}}",
        // Only Docker Compose knows what these become.
        "services: {web: {image: x, container_name: \"${WHO}\"}}",
        "services: {web: {image: x, extends: {file: more.yaml, service: a}}}",
        "include: [more.yaml]\nservices: {web: {image: x}}",
        "services: {web: {image: !weird x}}",
    ] {
        let gateway = Gateway::start("tcp://localhost:PORT", compose).await;
        let sent = gateway.sent("localhost");
        if !sent.is_empty() {
            wrong.push(format!(
                "{compose}: {} calls, first {}",
                sent.len(),
                sent[0]
            ));
            continue;
        }
        // The log says why and what to do.
        let log = gateway.log();
        let why = log
            .lines()
            .find(|l| l.contains("ERROR") && l.contains("'shop'"));
        let why = why.unwrap_or_else(|| panic!("no reason: {log}"));
        assert!(why.contains("docker-compose.hardened.yml"), "{why}");
        assert!(why.contains("'localhost'"), "{why}");

        // Taking the app off the list would hide its container from the check.
        let before = installed(gateway.dir.path());
        let gone = gateway.admin(reqwest::Method::DELETE, "/admin/apps/shop");
        assert_eq!(gone.send().await.unwrap().status(), 409);
        assert_eq!(gateway.install("other").await, 409);
        assert_eq!(installed(gateway.dir.path()), before);
        assert_eq!(gateway.sent("localhost"), Vec::<String>::new());
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// @lat: [[gateway#Gateway is the only way in#Names only Amoeba uses#Docker works by address or a free name]]
#[tokio::test(flavor = "multi_thread")]
async fn docker_is_used_by_address_or_by_a_name_no_app_uses() {
    // By address, an app may even be called like the proxy.
    let taken = "services: {web: {image: x, networks: {back: {aliases: [socket-proxy]}}}}";
    let gateway = Gateway::start("tcp://127.0.0.1:PORT", taken).await;
    assert!(!gateway.docker_calls.lock().unwrap().is_empty());
    assert!(
        gateway
            .sent("127.0.0.1")
            .iter()
            .any(|c| c.contains("-p shop"))
    );
    let log = gateway.log();
    let warning = log
        .lines()
        .find(|l| l.contains("WARN") && l.contains("'socket-proxy'"));
    assert!(warning.is_some_and(|l| l.contains("'shop'")), "{log}");

    let free = "services: {web: {image: x, container_name: shop-web}}";
    let gateway = Gateway::start("tcp://localhost:PORT", free).await;
    assert!(!gateway.docker_calls.lock().unwrap().is_empty());
    assert!(
        gateway
            .sent("localhost")
            .iter()
            .any(|c| c.contains("-p shop"))
    );
    let log = gateway.log();
    assert!(!log.contains("Docker is turned off"), "{log}");
    // Nor may a new app take the name, whatever the admin called the proxy.
    assert_eq!(gateway.install("localhost").await, 400);
    assert_eq!(gateway.install("other").await, 201);
}
