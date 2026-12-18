//! Concurrent first requests to a scale-to-zero app whose run state the
//! gateway does not know yet (never started or stopped by this process).
//! Every request must wait for the one start; none may be proxied to an
//! upstream that is not listening yet.
//!
//! IN-PROCESS: the `/v1` proxy only, a fake `docker` CLI first on `PATH`
//! (its `compose up` takes a while, then lets the upstream listen), and
//! `DOCKER_HOST` pointing nowhere. No Docker, no standalone gateway.

use amoeba::apps::state::AppLifecycleState;
use amoeba::auth::jwt::local_engine;
use amoeba::routing::proxy::proxy_handler;
use amoeba::state::AppState;
use axum::Router;
use axum::routing::any;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const ROUNDS: usize = 12;
const CONCURRENT: usize = 16;

/// A fake `docker`: `compose -p <project> up -d` sleeps, then creates
/// `<flags>/<project>`; the upstream listens only once that file exists.
fn fake_docker(flags: &Path) -> PathBuf {
    let dir = tempfile::tempdir().unwrap().keep();
    let script = dir.join("docker");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
project=""
prev=""
for a in "$@"; do
  if [ "$prev" = "-p" ]; then project="$a"; fi
  prev="$a"
done
case "$*" in
  *" up -d") sleep 0.4; touch "{}/$project"; exit 0 ;;
  compose*) exit 0 ;;
  *) exit 1 ;;
esac
"#,
            flags.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

/// Reserves a port without listening (connections are refused, and no
/// other socket can take it), then listens once `flag` exists.
fn upstream_after(flag: PathBuf) -> u16 {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    tokio::spawn(async move {
        while !flag.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let listener = socket.listen(128).unwrap();
        axum::serve(listener, Router::new().fallback(|| async { "ok" }))
            .await
            .unwrap();
    });
    port
}

// @lat: [[gateway#Cold start cap#Concurrent first requests start or join]]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_first_requests_all_wait_for_the_one_start() {
    let flags = tempfile::tempdir().unwrap();
    let bin = fake_docker(flags.path());
    unsafe {
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        std::env::set_var("PATH", path);
        std::env::set_var("DOCKER_HOST", "unix:///nonexistent/no-docker.sock");
    }
    let dir = tempfile::tempdir().unwrap();
    let mut services = serde_json::Map::new();
    for round in 0..ROUNDS {
        let project = format!("racer{round}");
        let port = upstream_after(flags.path().join(&project));
        let file = dir.path().join(format!("{project}.compose.yaml"));
        std::fs::write(&file, "services: {}\n").unwrap();
        services.insert(
            project.clone(),
            json!({
                "placement": { "type": "vm", "primary_service": "127.0.0.1", "port": port,
                               "cooldown_seconds": 60, "startup_timeout_seconds": 10 },
                "stack_spec": { "compose_file": file.to_str().unwrap(), "project_name": project },
                "public": true
            }),
        );
    }
    let catalog = dir.path().join("services.json");
    std::fs::write(
        &catalog,
        json!({
            "version": 1,
            "machines": { "local": { "type": "vm", "drivers": ["docker"], "resources": {} } },
            "services": services
        })
        .to_string(),
    )
    .unwrap();
    let state = AppState::new(
        catalog.to_str().unwrap(),
        "/nonexistent/users.json",
        Arc::new(local_engine("race-test-secret")),
        None,
    );
    for name in services.keys() {
        // Installed and ready; run state left unknown, as after a gateway start.
        state.set_app_state(name, Arc::new(AppLifecycleState::ready()));
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = listener.local_addr().unwrap().port();
    let app = Router::new()
        .route("/v1/:service_name/*subpath", any(proxy_handler))
        .with_state(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let client = reqwest::Client::new();
    let mut failures = Vec::new();
    for name in services.keys() {
        let mut tasks = Vec::new();
        for _ in 0..CONCURRENT {
            let client = client.clone();
            let url = format!("http://127.0.0.1:{gateway}/v1/{name}/ping");
            tasks.push(tokio::spawn(async move {
                let res = client.get(url).send().await.unwrap();
                let status = res.status().as_u16();
                (status, res.text().await.unwrap_or_default())
            }));
        }
        for t in tasks {
            let (status, body) = t.await.unwrap();
            if status != 200 {
                failures.push(format!("{name}: {status} {body}"));
            }
        }
    }
    eprintln!(
        "RACE rounds={ROUNDS} concurrent={CONCURRENT} requests={} failed={}",
        ROUNDS * CONCURRENT,
        failures.len()
    );
    for f in &failures {
        eprintln!("RACE {f}");
    }
    let _ = std::fs::remove_dir_all(&bin);
    assert!(
        failures.is_empty(),
        "{} requests skipped the start",
        failures.len()
    );
}
