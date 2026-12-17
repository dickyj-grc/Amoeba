//! Application lifecycle events, IN-PROCESS.
//!
//! The gateway's own router pieces (request_record outermost, the `/v1`
//! proxy, the app install routes) run against in-process upstreams. Apps are
//! started through a FAKE `docker` CLI put first on `PATH` for this test
//! binary (a shell script that answers `compose up`, `pull` and the like
//! without any container), and `DOCKER_HOST` points nowhere. Nothing here is
//! Docker, a real image pull or the standalone `amoeba` binary.

use amoeba::apps::state::AppLifecycleState;
use amoeba::auth::jwt::local_engine;
use amoeba::auth::middleware::{require_admin_role, unified_auth_middleware};
use amoeba::ledger::{Ledger, LedgerSettings};
use amoeba::metering::request_log::request_record;
use amoeba::routing::apps_admin::{install_app, uninstall_app};
use amoeba::routing::proxy::proxy_handler;
use amoeba::state::AppState;
use axum::routing::{any, delete, post};
use axum::{Router, middleware};
use serde_json::{Value, json};
use std::sync::{Arc, Once};
use std::time::Duration;
use tokio::net::TcpListener;

const SECRET: &str = "lifecycle-test-secret";
const PULL_CANARY: &str = "AMOEBACANARYPULLERRw4k2";
const START_CANARY: &str = "AMOEBACANARYSTARTERRh8q1";
const SECRET_CANARY: &str = "AMOEBACANARYSECRETVALz3n6";

/// Puts the fake `docker` first on `PATH`, once for this test binary.
fn fake_docker() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = tempfile::tempdir().unwrap().keep();
        let script = dir.join("docker");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
case "$*" in
  "image inspect "*) exit 1 ;;
  "pull "*slow*) sleep 3; exit 0 ;;
  "pull "*bad*) echo "denied: {PULL_CANARY}" >&2; exit 1 ;;
  "pull "*) exit 0 ;;
  compose*" -p slowup"*" up -d") sleep 1; exit 0 ;;
  compose*" -p fail"*" up -d") echo "boom {START_CANARY}" >&2; exit 1 ;;
  compose*) exit 0 ;;
  *) exit 1 ;;
esac
"#
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = format!(
            "{}:{}",
            dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        unsafe {
            std::env::set_var("PATH", path);
            std::env::set_var("DOCKER_HOST", "unix:///nonexistent/no-docker.sock");
            std::env::set_var("AMOEBA_READINESS_TIMEOUT_MS", "300");
            std::env::set_var("AMOEBA_PULL_TIMEOUT_SECS", "1");
        }
    });
}

async fn serve(app: Router) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

fn upstream() -> Router {
    Router::new().fallback(|| async { "ok" })
}

fn closed_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Gw {
    port: u16,
    state: Arc<AppState>,
    dir: tempfile::TempDir,
}

impl Gw {
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
    fn db(&self) -> std::path::PathBuf {
        self.dir.path().join("ledger.sqlite")
    }
    fn ledger(&self) -> Arc<Ledger> {
        self.state.ledger.get().unwrap().clone()
    }
}

fn token(sub: &str, org: &str, roles: &[&str]) -> String {
    let roles: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
    local_engine(SECRET)
        .issue_token(sub, Some(org), &roles, Duration::from_secs(600))
        .unwrap()
}

/// A gateway whose apps are those in `services`, the ledger on or off. The
/// catalog starts empty so no start-up readiness probe runs; the apps are
/// added after, marked ready and asleep (stopped by the gateway).
async fn spawn(services: Value, ledger: bool) -> Gw {
    fake_docker();
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    let machines = json!({ "local": { "type": "vm", "drivers": ["docker"], "resources": {} } });
    std::fs::write(
        &catalog,
        json!({"version": 1, "machines": machines, "services": {}}).to_string(),
    )
    .unwrap();
    let state = AppState::new(
        catalog.to_str().unwrap(),
        "/nonexistent/users.json",
        Arc::new(local_engine(SECRET)),
        None,
    );
    if ledger {
        let l = Ledger::open(LedgerSettings {
            path: dir
                .path()
                .join("ledger.sqlite")
                .to_str()
                .unwrap()
                .to_string(),
            environment: "test-isolated".into(),
            data_class: "synthetic_test".into(),
            queue_capacity: 256,
            durable_wait_ms: 2000,
            idle_gap_ms: 1_800_000,
            allow_test_clock: false,
            allow_test_hooks: false,
            test_writer_delay_ms: 0,
        })
        .unwrap();
        assert!(state.ledger.set(l).is_ok());
    }
    std::fs::write(
        &catalog,
        json!({"version": 1, "machines": machines, "services": services}).to_string(),
    )
    .unwrap();
    state.reload_catalog().unwrap();
    for name in services.as_object().unwrap().keys() {
        state.set_app_state(name, Arc::new(AppLifecycleState::ready()));
        // Asleep: stopped by the gateway, as after an idle stop.
        state.runtime_states.load()[name].mark_stopped();
    }
    let admin = Router::new()
        .route("/apps", post(install_app))
        .route("/apps/:name", delete(uninstall_app))
        .route_layer(middleware::from_fn(require_admin_role))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            unified_auth_middleware,
        ));
    let app = Router::new()
        .route("/v1/:service_name/*subpath", any(proxy_handler))
        .nest("/admin", admin)
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            request_record,
        ));
    let port = serve(app).await;
    Gw { port, state, dir }
}

/// A compose app at `port` that sleeps after 60 s idle.
fn compose_app(dir: &std::path::Path, project: &str, port: u16, tenant: Option<&str>) -> Value {
    let file = dir.join(format!("{project}.compose.yaml"));
    std::fs::write(&file, "services: {}\n").unwrap();
    let mut app = json!({
        "placement": { "type": "vm", "primary_service": "127.0.0.1", "port": port,
                       "cooldown_seconds": 60, "startup_timeout_seconds": 5 },
        "stack_spec": { "compose_file": file.to_str().unwrap(), "project_name": project },
        "permissions": { "read": ["user"] }
    });
    if let Some(t) = tenant {
        app["tenant"] = json!(t);
    }
    app
}

type Row = (
    String,         // kind/phase
    Option<String>, // operation_id
    Option<String>, // cause
    Option<String>, // reason
    Option<String>, // request_id
    Option<String>, // request_org
    String,         // orgs
);

fn rows(path: &std::path::Path, app: &str) -> Vec<Row> {
    let c = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    let mut stmt = c
        .prepare(
            "SELECT kind || '/' || phase, operation_id, cause, reason, request_id, request_org, orgs
             FROM app_lifecycle_events WHERE app = ?1 ORDER BY instance_seq",
        )
        .unwrap();
    stmt.query_map([app], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
            r.get(6)?,
        ))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// Waits until `app` has an event `kind/phase` stored.
async fn wait_for(gw: &Gw, app: &str, kind_phase: &str) {
    for _ in 0..300 {
        if gw.db().exists() && rows(&gw.db(), app).iter().any(|r| r.0 == kind_phase) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{app}: no {kind_phase} in {:#?}", rows(&gw.db(), app));
}

fn phases(rows: &[Row]) -> Vec<&str> {
    rows.iter().map(|r| r.0.as_str()).collect()
}

async fn get(gw: &Gw, path: &str, token: &str) -> (u16, String) {
    let res = reqwest::Client::new()
        .get(gw.url(path))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    let id = res.headers()["x-request-id"].to_str().unwrap().to_string();
    (res.status().as_u16(), id)
}

fn request_wake(
    path: &std::path::Path,
    request_id: &str,
) -> (Option<String>, Option<i64>, Option<i64>) {
    let c = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    c.query_row(
        "SELECT wake_id, wake_joined, wake_ms FROM http_requests WHERE request_id = ?1",
        [request_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

async fn wait_request(gw: &Gw, request_id: &str) {
    for _ in 0..300 {
        let found = rusqlite::Connection::open_with_flags(
            gw.db(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .ok()
        .and_then(|c| {
            c.query_row(
                "SELECT count(*) FROM http_requests WHERE request_id = ?1",
                [request_id],
                |r| r.get::<_, i64>(0),
            )
            .ok()
        });
        if found == Some(1) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("request {request_id} not stored");
}

// @lat: [[ledger#Application lifecycle events#Wakes]]
#[tokio::test]
async fn a_wake_is_recorded_once_and_tied_to_the_request_that_started_it() {
    let up = serve(upstream()).await;
    let tmp = tempfile::tempdir().unwrap();
    let gw = spawn(
        json!({ "napper": compose_app(tmp.path(), "napper", up, Some("org-a")) }),
        true,
    )
    .await;
    let alice = token("alice", "org-a", &["user"]);
    let (status, first) = get(&gw, "/v1/napper/ping", &alice).await;
    assert_eq!(status, 200);
    wait_for(&gw, "napper", "app.wake/completed").await;
    // Warm now: a second request wakes nothing.
    let (status, second) = get(&gw, "/v1/napper/ping", &alice).await;
    assert_eq!(status, 200);
    wait_request(&gw, &first).await;
    wait_request(&gw, &second).await;
    let r = rows(&gw.db(), "napper");
    assert_eq!(
        phases(&r),
        [
            "app.wake/requested",
            "app.start/requested",
            "app.start/completed",
            "app.ready/completed",
            "app.wake/completed"
        ]
    );
    let op = r[0].1.clone().unwrap();
    assert!(
        r.iter().all(|e| e.1.as_deref() == Some(op.as_str())),
        "one operation"
    );
    assert!(r.iter().all(|e| e.2.as_deref() == Some("request")));
    assert!(r.iter().all(|e| e.6 == r#"["org-a"]"#));
    assert_eq!(
        r[0].4.as_deref(),
        Some(first.as_str()),
        "the request that started it"
    );
    assert_eq!(r[0].5.as_deref(), Some("org-a"));
    let (wake_id, joined, wake_ms) = request_wake(&gw.db(), &first);
    assert_eq!(wake_id.as_deref(), Some(op.as_str()));
    assert_eq!(joined, Some(0));
    assert!(
        wake_ms.is_some(),
        "wake_ms is still the time this request waited"
    );
    assert_eq!(request_wake(&gw.db(), &second), (None, None, None));
    gw.ledger().shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_that_share_a_wake_record_it_once() {
    // The fake `docker compose up` for `slowup` takes a second, so all five
    // requests arrive while the one start runs.
    let up = serve(upstream()).await;
    let tmp = tempfile::tempdir().unwrap();
    let gw = Arc::new(
        spawn(
            json!({ "slowup": compose_app(tmp.path(), "slowup", up, None) }),
            true,
        )
        .await,
    );
    let alice = token("alice", "org-a", &["user"]);
    let mut tasks = Vec::new();
    for _ in 0..5 {
        let gw = gw.clone();
        let alice = alice.clone();
        tasks.push(tokio::spawn(async move {
            get(&gw, "/v1/slowup/ping", &alice).await
        }));
    }
    let mut ids = Vec::new();
    for t in tasks {
        let (status, id) = t.await.unwrap();
        assert_eq!(status, 200);
        ids.push(id);
    }
    for id in &ids {
        wait_request(&gw, id).await;
    }
    let r = rows(&gw.db(), "slowup");
    assert_eq!(
        phases(&r),
        [
            "app.wake/requested",
            "app.start/requested",
            "app.start/completed",
            "app.ready/completed",
            "app.wake/completed"
        ],
        "one wake, not five"
    );
    let op = r[0].1.clone().unwrap();
    let waits: Vec<_> = ids.iter().map(|id| request_wake(&gw.db(), id)).collect();
    assert!(
        waits.iter().all(|w| w.0.as_deref() == Some(op.as_str())),
        "{waits:?}"
    );
    assert_eq!(
        waits.iter().filter(|w| w.1 == Some(0)).count(),
        1,
        "one began it"
    );
    assert_eq!(
        waits.iter().filter(|w| w.1 == Some(1)).count(),
        4,
        "four joined"
    );
    assert!(
        ids.contains(r[0].4.as_ref().unwrap()),
        "it names one of them"
    );
    assert_eq!(
        r[0].5.as_deref(),
        Some("org-a"),
        "the triggering caller's org"
    );
    assert_eq!(r[0].6, "[]", "an app shared by all orgs");
    gw.ledger().shutdown();
}

#[tokio::test]
async fn failed_wakes_say_why_and_keep_no_output() {
    let tmp = tempfile::tempdir().unwrap();
    let up = serve(upstream()).await;
    let gw = spawn(
        json!({
            "fail-start": compose_app(tmp.path(), "fail-start", up, None),
            "deaf": compose_app(tmp.path(), "deaf", closed_port(), None),
        }),
        true,
    )
    .await;
    // `deaf` waits its own readiness budget: lower it for this test.
    let alice = token("alice", "org-a", &["user"]);
    let (status, _) = get(&gw, "/v1/fail-start/ping", &alice).await;
    assert_eq!(status, 503);
    wait_for(&gw, "fail-start", "app.wake/failed").await;
    let r = rows(&gw.db(), "fail-start");
    assert_eq!(
        phases(&r),
        [
            "app.wake/requested",
            "app.start/requested",
            "app.start/failed",
            "app.wake/failed"
        ]
    );
    assert_eq!(r[2].3.as_deref(), Some("start_failed"));
    assert_eq!(r[3].3.as_deref(), Some("start_failed"));

    let (status, _) = get(&gw, "/v1/deaf/ping", &alice).await;
    assert_eq!(status, 503);
    wait_for(&gw, "deaf", "app.wake/failed").await;
    let r = rows(&gw.db(), "deaf");
    assert_eq!(
        phases(&r),
        [
            "app.wake/requested",
            "app.start/requested",
            "app.start/completed",
            "app.ready/failed",
            "app.wake/failed"
        ]
    );
    assert_eq!(r[3].3.as_deref(), Some("not_ready"));
    gw.ledger().shutdown();
    let mut bytes = Vec::new();
    for f in ["ledger.sqlite", "ledger.sqlite-wal", "ledger.sqlite-shm"] {
        bytes.extend(std::fs::read(gw.dir.path().join(f)).unwrap_or_default());
    }
    let text = String::from_utf8_lossy(&bytes);
    assert!(!text.contains(START_CANARY), "driver output is not stored");
    assert!(!text.contains(&alice), "no token");
}

// @lat: [[ledger#Application lifecycle events#Image pulls and preparation]]
#[tokio::test]
async fn image_pulls_are_recorded_when_they_happen_with_a_reason_only() {
    let gw = spawn(json!({}), true).await;
    let image = |name: &str| {
        json!({
            "placement": { "type": "vm", "ip": "127.0.0.1", "port": closed_port(), "cooldown_seconds": 60 },
            "container": { "image": format!("test/{name}:1") },
            "permissions": { "read": ["user"] },
            "tenant": "org-a"
        })
    };
    let services = json!({
        "pull-ok": image("pull-ok"),
        "pull-bad": image("pull-bad"),
        "pull-slow": image("pull-slow"),
    });
    let catalog = gw.state.catalog_path.clone();
    let mut doc: Value = serde_json::from_str(&std::fs::read_to_string(&catalog).unwrap()).unwrap();
    doc["services"] = services;
    std::fs::write(&catalog, doc.to_string()).unwrap();
    gw.state.reload_catalog().unwrap();
    for name in ["pull-ok", "pull-bad", "pull-slow"] {
        amoeba::apps::manager::spawn_readiness_probe(gw.state.clone(), name.into(), "retry");
    }
    wait_for(&gw, "pull-ok", "app.start/failed").await;
    wait_for(&gw, "pull-bad", "image.pull/failed").await;
    wait_for(&gw, "pull-slow", "image.pull/failed").await;
    let ok = rows(&gw.db(), "pull-ok");
    // Pulled, then the container start fails: there is no Docker here.
    assert_eq!(
        phases(&ok),
        [
            "image.pull/requested",
            "image.pull/completed",
            "app.start/requested",
            "app.start/failed"
        ]
    );
    let op = ok[0].1.clone().unwrap();
    assert!(
        ok.iter()
            .all(|e| e.1.as_deref() == Some(op.as_str()) && e.2.as_deref() == Some("retry"))
    );
    let bad = rows(&gw.db(), "pull-bad");
    assert_eq!(phases(&bad), ["image.pull/requested", "image.pull/failed"]);
    assert_eq!(bad[1].3.as_deref(), Some("pull_failed"));
    let slow = rows(&gw.db(), "pull-slow");
    assert_eq!(phases(&slow), ["image.pull/requested", "image.pull/failed"]);
    assert_eq!(slow[1].3.as_deref(), Some("pull_timeout"));
    gw.ledger().shutdown();
    let text = String::from_utf8_lossy(&std::fs::read(gw.db()).unwrap()).to_string();
    assert!(!text.contains(PULL_CANARY), "pull output is not stored");
    assert!(
        !text.contains("test/pull-ok"),
        "image references are not stored"
    );
}

// @lat: [[ledger#Application lifecycle events#Sleep and stops]]
#[tokio::test]
async fn stops_are_recorded_as_requested_then_completed_or_failed() {
    let gw = spawn(json!({}), true).await;
    let ledger = gw.ledger();
    let orgs = vec!["org-a".to_string()];
    assert!(
        amoeba::lifecycle::reaper::stop_recorded(
            Some(&ledger),
            "napper",
            &orgs,
            "idle",
            || async { true }
        )
        .await
    );
    assert!(
        !amoeba::lifecycle::reaper::stop_recorded(
            Some(&ledger),
            "napper",
            &orgs,
            "idle",
            || async { false }
        )
        .await
    );
    // With the ledger off the stop still runs; nothing is recorded.
    assert!(
        amoeba::lifecycle::reaper::stop_recorded(None, "napper", &orgs, "idle", || async { true })
            .await
    );
    ledger.shutdown();
    let r = rows(&gw.db(), "napper");
    assert_eq!(
        phases(&r),
        [
            "app.stop/requested",
            "app.stop/completed",
            "app.stop/requested",
            "app.stop/failed"
        ]
    );
    assert_eq!(r[0].1, r[1].1);
    assert_ne!(r[0].1, r[2].1, "each stop is its own operation");
    assert!(r.iter().all(|e| e.2.as_deref() == Some("idle")));
    assert_eq!(r[3].3.as_deref(), Some("stop_failed"));
}

fn package(version: &str) -> Vec<u8> {
    use std::io::Write;
    let manifest = format!(
        r#"
api_version: v1
name: lifecycle-upgraded
version: {version}
description: Lifecycle test app
app:
  type: image
  image: test/upgraded:{version}
placement:
  port: 8080
  cooldown_seconds: 60
permissions:
  read: [admin]
schema:
  secrets:
    TOKEN:
      description: API token
      required: true
"#
    );
    let mut buf = Vec::new();
    {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
        let options: zip::write::FileOptions<()> = zip::write::FileOptions::default();
        zip.start_file("amoeba.yaml", options).unwrap();
        zip.write_all(manifest.as_bytes()).unwrap();
        zip.finish().unwrap();
    }
    buf
}

async fn install(gw: &Gw, admin: &str, version: &str) -> u16 {
    let values = json!({"replace": true, "secrets": {"TOKEN": SECRET_CANARY}}).to_string();
    let form = reqwest::multipart::Form::new()
        .part(
            "package",
            reqwest::multipart::Part::bytes(package(version)).file_name("p.amoeba.zip"),
        )
        .text("values", values);
    reqwest::Client::new()
        .post(gw.url("/admin/apps"))
        .bearer_auth(admin)
        .multipart(form)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

// @lat: [[ledger#Application lifecycle events#Installs and upgrades]]
#[tokio::test]
async fn installs_upgrades_and_uninstalls_are_catalog_events() {
    let gw = spawn(json!({}), true).await;
    let admin = token("root", "org-a", &["admin"]);
    assert_eq!(install(&gw, &admin, "1.0.0").await, 201);
    assert_eq!(install(&gw, &admin, "1.1.0").await, 201);
    let res = reqwest::Client::new()
        .delete(gw.url("/admin/apps/lifecycle-upgraded"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 204);
    wait_for(&gw, "lifecycle-upgraded", "app.uninstall/completed").await;
    let c =
        rusqlite::Connection::open_with_flags(gw.db(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let catalog: Vec<(String, Option<String>, Option<String>)> = c
        .prepare(
            "SELECT kind, version_from, version_to FROM app_lifecycle_events
             WHERE app = 'lifecycle-upgraded' AND cause = 'catalog_updated' ORDER BY instance_seq",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        catalog,
        [
            ("app.install".into(), None, Some("1.0.0".into())),
            (
                "app.upgrade".into(),
                Some("1.0.0".into()),
                Some("1.1.0".into())
            ),
            ("app.uninstall".into(), None, None),
        ]
    );
    let rollbacks: i64 = c
        .query_row(
            "SELECT count(*) FROM app_lifecycle_events WHERE kind LIKE '%rollback%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rollbacks, 0, "no application rollback exists to record");
    drop(c);
    gw.ledger().shutdown();
    let mut bytes = Vec::new();
    for f in ["ledger.sqlite", "ledger.sqlite-wal", "ledger.sqlite-shm"] {
        bytes.extend(std::fs::read(gw.dir.path().join(f)).unwrap_or_default());
    }
    let text = String::from_utf8_lossy(&bytes);
    assert!(!text.contains(SECRET_CANARY), "no secret values");
    assert!(!text.contains(&admin), "no token");
}

#[tokio::test]
async fn with_the_ledger_off_wakes_work_and_still_note_their_id() {
    let up = serve(upstream()).await;
    let tmp = tempfile::tempdir().unwrap();
    let gw = spawn(
        json!({ "napper": compose_app(tmp.path(), "napper-off", up, None) }),
        false,
    )
    .await;
    let alice = token("alice", "org-a", &["user"]);
    let (status, id) = get(&gw, "/v1/napper/ping", &alice).await;
    assert_eq!(status, 200);
    assert!(gw.state.ledger.get().is_none());
    let record = gw
        .state
        .requests
        .recent()
        .into_iter()
        .find(|r| r.request_id == id)
        .unwrap();
    assert!(record.wake_id.is_some());
    assert_eq!(record.wake_joined, Some(false));
    assert_eq!(record.ledger, None);
    assert!(!gw.db().exists(), "no store without [ledger]");
}
