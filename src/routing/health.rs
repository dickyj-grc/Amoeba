//! Unauthenticated health probes for container orchestrators and load
//! balancers: `/healthz` (the process answers) and `/readyz` (it can serve).

use crate::auth::AuthMode;
use crate::config::schema::ServiceCatalog;
use crate::state::AppState;
use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;

/// How long `/readyz` waits for the Docker Engine to answer a ping.
const DOCKER_PING_TIMEOUT: Duration = Duration::from_secs(3);

/// The process is up and answering HTTP. Never checks dependencies, so a
/// Docker outage does not get the gateway restarted in a loop.
// @lat: [[gateway#Gateway#Health checks]]
pub async fn healthz() -> &'static str {
    "ok"
}

#[derive(Serialize, Debug, PartialEq)]
pub struct Check {
    pub name: &'static str,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Serialize)]
pub struct Readiness {
    pub ready: bool,
    pub checks: Vec<Check>,
}

/// Whether this catalog runs any app with Docker, so a Docker ping matters.
pub fn needs_docker(catalog: &ServiceCatalog) -> bool {
    catalog
        .machines
        .values()
        .any(|m| m.drivers.iter().any(|d| d == "docker"))
}

/// The gateway can serve: its catalog file loads, its JWKS keys are cached
/// (JWKS mode), and Docker answers when the catalog uses it. 503 otherwise,
/// with each check's result in the body.
// @lat: [[gateway#Gateway#Health checks]]
pub async fn readyz(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let mut checks = Vec::new();

    // The error is not Send, so only its text may live across the awaits below.
    let catalog_error = crate::config::watcher::load_catalog(&state.catalog_path)
        .err()
        .map(|e| e.to_string());
    checks.push(Check {
        name: "catalog",
        ok: catalog_error.is_none(),
        detail: catalog_error,
    });

    if let AuthMode::Jwks { cached_keys, .. } = &state.jwt_engine.mode {
        let keys = cached_keys.read().await.keys.len();
        checks.push(Check {
            name: "jwks",
            ok: keys > 0,
            detail: (keys == 0).then(|| "no signing keys cached".to_string()),
        });
    }

    if needs_docker(&state.catalog.load()) {
        let detail = match state.docker() {
            None => Some("not connected to the Docker Engine".to_string()),
            Some(docker) => match tokio::time::timeout(DOCKER_PING_TIMEOUT, docker.ping()).await {
                Ok(Ok(_)) => None,
                Ok(Err(e)) => Some(e.to_string()),
                Err(_) => Some("Docker did not answer within 3 seconds".to_string()),
            },
        };
        checks.push(Check {
            name: "docker",
            ok: detail.is_none(),
            detail,
        });
    }

    let ready = checks.iter().all(|c| c.ok);
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(Readiness { ready, checks }))
}

#[cfg(test)]
mod tests {
    use super::*;

    // @lat: [[gateway#Gateway#Health checks#Docker only when used]]
    #[test]
    fn docker_matters_only_when_a_machine_uses_it() {
        let catalog = |driver: &str| -> ServiceCatalog {
            serde_json::from_str(&format!(
                r#"{{"version":1,"machines":{{"m":{{"type":"vm","drivers":["{driver}"],"resources":{{}}}}}},"services":{{}}}}"#
            ))
            .unwrap()
        };
        assert!(needs_docker(&catalog("docker")));
        assert!(!needs_docker(&catalog("apple-container")));
        let empty: ServiceCatalog =
            serde_json::from_str(r#"{"version":1,"machines":{},"services":{}}"#).unwrap();
        assert!(!needs_docker(&empty));
    }
}
