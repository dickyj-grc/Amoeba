//! A lockdown from start to end, with the real gateway and `amoeba-admin`:
//! everything from before is refused, the saved keys are renewed, and only
//! the server opens it again. And the decoy key.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PASSWORD: &str = "a-long-password";

struct Gateway {
    child: Child,
    base: String,
    http: reqwest::Client,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// An admin `ana`, one app with a saved key in a header, one without an app.
fn home() -> (tempfile::TempDir, u16) {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let at = |name: &str| dir.path().join(name);
    std::fs::write(
        at("config.toml"),
        format!(
            "[server]\nbind_addr = \"127.0.0.1:{port}\"\n[auth]\nmode = \"local_jwt\"\n\
             jwt_secret = \"0123456789abcdef0123456789abcdef\"\nusers_file = \"{}\"\n\
             revocation_file = \"{}\"\n",
            at("users.json").display(),
            at("revoked.json").display()
        ),
    )
    .unwrap();
    let services = json!({
        "version": 1,
        "machines": { "local": { "type": "vm", "drivers": ["docker"], "resources": {} } },
        "services": { "stripe": {
            "placement": { "type": "vm", "ip": "127.0.0.1", "port": 1, "cooldown_seconds": 0 },
            "container": { "image": "does-not-exist-in-this-test" },
            "permissions": { "read": ["admin"] },
            "upstream_auth": { "type": "bearer_static", "token_secret": "stripe/KEY" },
        }}
    });
    std::fs::write(at("services.json"), services.to_string()).unwrap();
    for (app, key) in [("stripe", "KEY"), ("gone", "OLD")] {
        std::fs::create_dir_all(at("secrets").join(app)).unwrap();
        std::fs::write(at("secrets").join(app).join(key), "old-key").unwrap();
    }
    let added = admin(
        dir.path(),
        &[
            "add-user", "ana", PASSWORD, "--roles", "admin", "--org", "o",
        ],
    );
    assert!(added.0, "{}", added.1);
    (dir, port)
}

/// `amoeba-admin` with the state in `dir`: whether it worked, and what it said.
fn admin(dir: &Path, args: &[&str]) -> (bool, String) {
    let place: [PathBuf; 2] = if args[0] == "add-user" {
        ["--users-file".into(), dir.join("users.json")]
    } else {
        ["--dir".into(), dir.to_path_buf()]
    };
    let out = Command::new(env!("CARGO_BIN_EXE_amoeba-admin"))
        .args(args)
        .args(place)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

async fn start(dir: &Path, port: u16, env: &[(&str, &str)]) -> Gateway {
    let child = Command::new(env!("CARGO_BIN_EXE_amoeba"))
        .env("AMOEBA_CONFIG", dir.join("config.toml"))
        .env("AMOEBA_SERVICES_FILE", dir.join("services.json"))
        .env("AMOEBA_SECRETS_DIR", dir.join("secrets"))
        .env("AMOEBA_IDENTITY_KEY_FILE", dir.join("identity_key"))
        .env("DOCKER_HOST", "unix:///nonexistent-in-this-test.sock")
        .env_remove("AMOEBA_BOOTSTRAP")
        .envs(env.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let gw = Gateway {
        child,
        base: format!("http://127.0.0.1:{port}"),
        http: reqwest::Client::builder().no_proxy().build().unwrap(),
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while gw
        .http
        .get(format!("{}/healthz", gw.base))
        .send()
        .await
        .is_err()
    {
        assert!(Instant::now() < deadline, "the gateway did not start");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    gw
}

impl Gateway {
    async fn call(&self, method: &str, path: &str, token: &str, body: Value) -> (u16, Value) {
        let res = self
            .http
            .request(method.parse().unwrap(), format!("{}{path}", self.base))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = res.status().as_u16();
        (status, res.json().await.unwrap_or(Value::Null))
    }

    async fn sign_in(&self) -> String {
        let body = json!({ "username": "ana", "password": PASSWORD });
        let (status, body) = self.call("POST", "/auth/login", "", body).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    }

    /// Waits for the gateway to end by itself, as it does to apply a
    /// lockdown, and returns its exit code.
    async fn ended(mut self) -> Option<i32> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            assert!(Instant::now() < deadline, "the gateway did not restart");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// A token from the second of the lockdown itself is refused.
async fn next_second() {
    tokio::time::sleep(Duration::from_millis(1100)).await;
}

// @lat: [[lockdown#From start to end]]
#[tokio::test]
async fn a_lockdown_ends_everything_until_the_server_opens_it() {
    let (dir, port) = home();
    let gw = start(dir.path(), port, &[]).await;
    let session = gw.sign_in().await;
    let personal = json!({ "kind": "admin", "label": "t", "ttl_seconds": 86_400 });
    let (_, personal) = gw.call("POST", "/auth/mcp-token", &session, personal).await;
    let personal = personal["token"].as_str().unwrap().to_string();

    // A longer-lived token may see the keys, not change them or lock down.
    let (status, keys) = gw.call("GET", "/admin/keys", &personal, json!({})).await;
    assert_eq!(status, 200);
    assert_eq!(keys["locked"], Value::Null);
    assert_eq!(keys["keys"][1]["app"], "stripe");
    assert_eq!(keys["keys"][1]["used_as"], json!(["request_header"]));
    assert!(!keys.to_string().contains("old-key"));
    let new = || json!({ "value": "new-key" });
    let stripe = "/admin/keys/stripe/KEY";
    assert_eq!(gw.call("PUT", stripe, &personal, new()).await.0, 403);
    let lock = || json!({ "reason": "test" });
    assert_eq!(
        gw.call("POST", "/admin/lockdown", &personal, lock())
            .await
            .0,
        403
    );

    assert_eq!(
        gw.call("POST", "/admin/lockdown", &session, lock()).await.0,
        202
    );
    assert_eq!(gw.ended().await, Some(75));
    let gw = start(dir.path(), port, &[]).await;
    for old in [&session, &personal] {
        assert_eq!(gw.call("GET", "/admin/keys", old, json!({})).await.0, 401);
    }
    next_second().await;
    let session = gw.sign_in().await;
    for (method, path) in [
        ("GET", "/admin/users"),
        ("GET", "/v1/stripe/x"),
        ("POST", "/mcp/hub"),
        ("POST", "/auth/mcp-token"),
    ] {
        let (status, body) = gw.call(method, path, &session, json!({})).await;
        assert_eq!(
            (status, &body["error"]),
            (503, &json!("locked_down")),
            "{path}"
        );
    }

    // The checklist: the same key again is no renewal.
    let same = json!({ "value": "old-key" });
    assert_eq!(gw.call("PUT", stripe, &session, same).await.0, 400);
    let spaces = json!({ "value": "two words" });
    assert_eq!(gw.call("PUT", stripe, &session, spaces).await.0, 400);
    for unknown in ["/admin/keys/stripe/NONE", "/admin/keys/..%2Fusers.json/x"] {
        assert_eq!(gw.call("PUT", unknown, &session, new()).await.0, 404);
    }
    assert_eq!(gw.call("PUT", stripe, &session, new()).await.0, 204);
    let saved = std::fs::read_to_string(dir.path().join("secrets/stripe/KEY")).unwrap();
    assert_eq!(saved, "new-key");
    let (ok, said) = admin(dir.path(), &["unlock"]);
    assert!(!ok && said.contains("gone/OLD"), "{said}");
    let gone = "/admin/keys/gone/OLD/revoked";
    assert_eq!(gw.call("POST", gone, &session, json!({})).await.0, 204);
    let (_, keys) = gw.call("GET", "/admin/keys", &session, json!({})).await;
    assert_eq!(keys["keys"][0]["done"]["how"], "revoked");
    assert_eq!(keys["keys"][1]["done"]["by"], "ana");

    let (ok, said) = admin(dir.path(), &["unlock"]);
    assert!(ok, "{said}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while gw.call("GET", "/admin/users", &session, json!({})).await.0 != 200 {
        assert!(Instant::now() < deadline, "it did not open");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        gw.call("GET", "/admin/users", &personal, json!({})).await.0,
        401,
        "opening brings no old token back"
    );
}

#[tokio::test]
async fn the_server_can_lock_a_running_gateway() {
    let (dir, port) = home();
    let gw = start(dir.path(), port, &[]).await;
    let (ok, said) = admin(dir.path(), &["lockdown", "--reason", "drill"]);
    assert!(ok, "{said}");
    assert_eq!(gw.ended().await, Some(75));
    let gw = start(dir.path(), port, &[]).await;
    next_second().await;
    let session = gw.sign_in().await;
    let (_, keys) = gw.call("GET", "/admin/keys", &session, json!({})).await;
    assert_eq!(keys["locked"]["reason"], "drill");
}

/// Accepts one alert and returns its body.
async fn webhook(listener: tokio::net::TcpListener) -> Value {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut text = String::new();
    while !text.ends_with('}') {
        let mut buf = [0; 4096];
        let n = stream.read(&mut buf).await.unwrap();
        text.push_str(std::str::from_utf8(&buf[..n]).unwrap());
    }
    stream
        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
        .await
        .unwrap();
    serde_json::from_str(text.split("\r\n\r\n").nth(1).unwrap()).unwrap()
}

// @lat: [[lockdown#Decoy key#Use]]
#[tokio::test]
async fn using_the_decoy_alerts_and_locks_down_only_when_asked_to() {
    for lock in [false, true] {
        let (dir, port) = home();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        let mut env = vec![("AMOEBA_ALERT_WEBHOOK_URL", url.as_str())];
        if lock {
            env.push(("AMOEBA_DECOY_LOCKDOWN", "1"));
        }
        let gw = start(dir.path(), port, &env).await;
        let decoy = std::fs::read_to_string(dir.path().join("admin-token")).unwrap();
        let (status, _) = gw.call("GET", "/admin/users", &decoy, json!({})).await;
        assert_eq!(status, 401);
        let alert = tokio::time::timeout(Duration::from_secs(10), webhook(listener))
            .await
            .expect("an alert");
        assert_eq!(alert["event"], "decoy_key_used");
        assert_eq!(alert["address"], "127.0.0.1");
        assert!(!alert.to_string().contains(&decoy));
        if lock {
            assert_eq!(gw.ended().await, Some(75));
        } else {
            gw.sign_in().await;
        }
    }
}
