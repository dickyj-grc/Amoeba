//! `amoeba-skills` entry point. Configuration comes from the environment:
//!
//! - `SKILLS_REPO`: the bare Git repository (default `/data/skills.git`),
//!   in an app data folder with `backup: true`. Created on first start.
//! - `SKILLS_SEED_DIR`: starter skills, published when the repository is
//!   created (default `/seed`, if it exists). Never read again after that.
//! - `SKILLS_GIT_ALLOWED_HOSTS`: comma-separated Git hosts that may resolve
//!   to internal addresses (a self-hosted Git server). Others are refused.
//! - `SKILLS_RUN_LOG`: run records of sandboxed scripts (default
//!   `runs.jsonl` next to the repository).
//! - `PORT` (default 8080).
//! - `AMOEBA_IDENTITY_PUBLIC_KEY` and `AMOEBA_SERVICE_NAME`: set by Amoeba.
//!   With both, callers must present a gateway-signed `x-amoeba-identity`.

use amoeba_skills::import::ImportConfig;
use amoeba_skills::store::GitStore;
use amoeba_skills::{IdentityKey, Service, router};
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{error, info, warn};

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    if let Err(e) = run().await {
        error!("{e}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    // The repository lives in this app's own data folder. After an
    // `amoeba-admin restore` it can be owned by another user id, which
    // libgit2 would otherwise refuse to open.
    // SAFETY: called once at startup, before any other libgit2 use.
    unsafe {
        git2::opts::set_verify_owner_validation(false).map_err(|e| e.to_string())?;
    }
    let repo = PathBuf::from(env("SKILLS_REPO").unwrap_or_else(|| "/data/skills.git".into()));
    let seed = PathBuf::from(env("SKILLS_SEED_DIR").unwrap_or_else(|| "/seed".into()));
    let (store, skipped) = GitStore::open(&repo, Some(&seed)).map_err(|e| format!("{e:?}"))?;
    for s in skipped {
        warn!("starter skill skipped: {s}");
    }
    let identity_key = match (
        env("AMOEBA_IDENTITY_PUBLIC_KEY"),
        env("AMOEBA_SERVICE_NAME"),
    ) {
        (Some(key), Some(service)) => {
            info!(%service, "callers must present a gateway-signed identity");
            Some(IdentityKey::new(&key, &service)?)
        }
        _ => {
            warn!(
                "AMOEBA_IDENTITY_PUBLIC_KEY or AMOEBA_SERVICE_NAME is not set: trusting the plain x-amoeba-* headers, so this service must be reachable only from the gateway"
            );
            None
        }
    };
    let import = ImportConfig {
        allowed_hosts: env("SKILLS_GIT_ALLOWED_HOSTS")
            .map(|h| {
                h.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
        ..Default::default()
    };
    // Every sandboxed run gets a record here, next to the repository.
    let runs_path = env("SKILLS_RUN_LOG").map(PathBuf::from).unwrap_or_else(|| {
        repo.parent()
            .unwrap_or(std::path::Path::new("/data"))
            .join("runs.jsonl")
    });
    let runs = amoeba_skills::run::RunLog::open(&runs_path)
        .map_err(|e| format!("opening {}: {e}", runs_path.display()))?;
    // The per-run container lives in the gateway, which this service never
    // reaches with a Docker socket. Until it exists, sandbox skills cannot
    // be published or run.
    info!("no sandbox runner: sandbox skills are refused");
    let svc = Service::from_git_sandboxed(
        Arc::new(store),
        identity_key,
        import,
        None,
        Some(Arc::new(runs)),
    );
    let port = env("PORT").unwrap_or_else(|| "8080".into());
    let addr = format!("0.0.0.0:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("binding {addr}: {e}"))?;
    info!("amoeba-skills listening on {addr}");
    axum::serve(listener, router(svc))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .map_err(|e| e.to_string())
}
