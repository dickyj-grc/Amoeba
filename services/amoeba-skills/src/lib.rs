//! Amoeba skills service: a company's AI skills (`SKILL.md` folders) in one
//! Git repository, served through the Amoeba gateway. Staff find and read
//! skills from their AI client through `/mcp/hub` and propose new ones or
//! revisions; admins review, publish, archive and roll back from the
//! console.
//!
//! The service holds content; the gateway decides access. Each published
//! skill is its own access-catalog action, so the gateway grants it per
//! role and its ledger records which skill was fetched. The service trusts
//! the caller identity the gateway sends: signed (`x-amoeba-identity`) when
//! `AMOEBA_IDENTITY_PUBLIC_KEY` is set, else the plain `x-amoeba-*`
//! headers, so it must be reachable only from the gateway.
//!
//! A skill is instructions the AI client follows on its own side. Amoeba
//! sees the fetch and the calls made through Amoeba afterwards, not
//! whether the skill ran or succeeded: say "fetched", never "executed".

mod api;
mod catalog;
pub mod import;
pub mod run;
pub mod store;
pub mod validate;

use axum::Json;
use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::json;
use std::sync::Arc;
use store::{SkillStore, StoreError};

/// The caller, as the gateway verified it.
#[derive(Debug, Clone, Default)]
pub struct Identity {
    pub user: String,
    pub org: Option<String>,
    pub roles: Vec<String>,
}

impl Identity {
    pub fn is_admin(&self) -> bool {
        self.roles.iter().any(|r| r == "admin")
    }
}

/// The gateway's Ed25519 public key and this service's name, the `aud` its
/// identity tokens carry.
#[derive(Clone)]
pub struct IdentityKey {
    public_key: Vec<u8>,
    service: String,
}

impl IdentityKey {
    /// From `AMOEBA_IDENTITY_PUBLIC_KEY` (base64url, no padding) and
    /// `AMOEBA_SERVICE_NAME`, as Amoeba sets them.
    pub fn new(public_key: &str, service: &str) -> Result<Self, String> {
        use base64::Engine;
        let public_key = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(public_key.trim())
            .map_err(|e| format!("AMOEBA_IDENTITY_PUBLIC_KEY is not base64url: {e}"))?;
        if public_key.len() != 32 {
            return Err("AMOEBA_IDENTITY_PUBLIC_KEY is not an Ed25519 public key".into());
        }
        Ok(Self {
            public_key,
            service: service.to_string(),
        })
    }
}

#[derive(serde::Deserialize)]
struct IdentityClaims {
    sub: String,
    #[serde(default)]
    org_id: Option<String>,
    #[serde(default)]
    roles: Vec<String>,
}

impl Identity {
    /// The caller of a request: from the signed `x-amoeba-identity` token
    /// when the service has the gateway's key, else from the plain headers.
    /// A missing or invalid token is a 401.
    pub fn from_request(svc: &Service, headers: &HeaderMap) -> Result<Self, ApiError> {
        let Some(key) = &svc.identity_key else {
            return Ok(Self::from_headers(headers));
        };
        let unauthenticated =
            |message: &str| ApiError::new(StatusCode::UNAUTHORIZED, "unauthenticated", message);
        let token = headers
            .get("x-amoeba-identity")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                unauthenticated(
                    "missing x-amoeba-identity: call this service through the Amoeba gateway",
                )
            })?;
        let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::EdDSA);
        validation.set_audience(&[&key.service]);
        validation.set_issuer(&["amoeba"]);
        let claims = jsonwebtoken::decode::<IdentityClaims>(
            token,
            &jsonwebtoken::DecodingKey::from_ed_der(&key.public_key),
            &validation,
        )
        .map_err(|_| unauthenticated("invalid x-amoeba-identity"))?
        .claims;
        Ok(Identity {
            user: claims.sub,
            org: claims.org_id,
            roles: claims.roles,
        })
    }

    /// The caller from the plain gateway headers. Trust only when nothing
    /// but the gateway can reach the service.
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let get = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        Identity {
            user: get("x-amoeba-user").unwrap_or_default(),
            org: get("x-amoeba-org"),
            roles: get("x-amoeba-roles")
                .map(|r| {
                    r.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
}

/// An error response: `{"error": code, "message": ..., ...}`.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            extra: Default::default(),
        }
    }

    pub fn forbidden(message: &str) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
    }
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::NotFound(m) => ApiError::new(StatusCode::NOT_FOUND, "not-found", m),
            StoreError::Conflict { message, current } => {
                let mut e = ApiError::new(StatusCode::CONFLICT, "conflict", message);
                e.extra.insert("current_version".into(), json!(current));
                e
            }
            StoreError::Invalid(errors) => {
                let mut e = ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid",
                    "the skill is not valid",
                );
                e.extra.insert("errors".into(), json!(errors));
                e
            }
            StoreError::Refused(m) => ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "refused", m),
            StoreError::Internal(m) => {
                tracing::error!("store error: {m}");
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "the skill store failed",
                )
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = self.extra;
        body.insert("error".into(), json!(self.code));
        body.insert("message".into(), json!(self.message));
        (self.status, Json(serde_json::Value::Object(body))).into_response()
    }
}

pub struct Service {
    pub store: Arc<dyn SkillStore>,
    /// The Git store itself, for importing from other repos.
    git: Option<Arc<store::GitStore>>,
    import: import::ImportConfig,
    /// Set: callers must present a gateway-signed identity token.
    identity_key: Option<IdentityKey>,
    /// The repository folder, for exports.
    repo_path: Option<std::path::PathBuf>,
    /// Runs sandboxed scripts; none until the gateway offers isolation.
    runner: Option<Arc<dyn run::Runner>>,
    runs: Option<Arc<run::RunLog>>,
}

impl Service {
    pub fn new(
        store: Arc<dyn SkillStore>,
        identity_key: Option<IdentityKey>,
        repo_path: Option<std::path::PathBuf>,
    ) -> Arc<Self> {
        Self::sandboxed(store, identity_key, repo_path, None, None)
    }

    /// A service that can also run sandboxed scripts through `runner`,
    /// recording each run in `runs`.
    pub fn sandboxed(
        store: Arc<dyn SkillStore>,
        identity_key: Option<IdentityKey>,
        repo_path: Option<std::path::PathBuf>,
        runner: Option<Arc<dyn run::Runner>>,
        runs: Option<Arc<run::RunLog>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            git: None,
            import: Default::default(),
            identity_key,
            repo_path,
            runner,
            runs,
        })
    }

    /// A service on a Git store, with importing from other repos.
    pub fn from_git(
        git: Arc<store::GitStore>,
        identity_key: Option<IdentityKey>,
        import: import::ImportConfig,
    ) -> Arc<Self> {
        Self::from_git_sandboxed(git, identity_key, import, None, None)
    }

    /// A service on a Git store that imports from other repos and can also
    /// run sandboxed scripts through `runner`, recording each run in `runs`.
    pub fn from_git_sandboxed(
        git: Arc<store::GitStore>,
        identity_key: Option<IdentityKey>,
        import: import::ImportConfig,
        runner: Option<Arc<dyn run::Runner>>,
        runs: Option<Arc<run::RunLog>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store: git.clone(),
            repo_path: Some(git.repo_path().to_path_buf()),
            git: Some(git),
            import,
            identity_key,
            runner,
            runs,
        })
    }

    /// Runs a blocking call on the Git store, for imports.
    pub(crate) async fn git<T, F>(&self, f: F) -> Result<T, ApiError>
    where
        T: Send + 'static,
        F: FnOnce(&store::GitStore, &import::ImportConfig) -> store::Result<T> + Send + 'static,
    {
        let Some(git) = self.git.clone() else {
            return Err(ApiError::new(
                StatusCode::NOT_IMPLEMENTED,
                "unsupported",
                "this store cannot import from Git",
            ));
        };
        let cfg = self.import.clone();
        tokio::task::spawn_blocking(move || f(&git, &cfg))
            .await
            .map_err(|e| ApiError::from(StoreError::Internal(e.to_string())))?
            .map_err(ApiError::from)
    }

    /// Runs a blocking store call off the async workers.
    pub(crate) async fn blocking<T, F>(&self, f: F) -> Result<T, ApiError>
    where
        T: Send + 'static,
        F: FnOnce(&dyn SkillStore) -> store::Result<T> + Send + 'static,
    {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || f(store.as_ref()))
            .await
            .map_err(|e| ApiError::from(StoreError::Internal(e.to_string())))?
            .map_err(ApiError::from)
    }
}

pub fn router(svc: Arc<Service>) -> Router {
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/access-catalog", get(catalog::get))
        .route("/skills", get(api::list))
        .route("/skills/:name", get(api::read))
        .route("/skills/:name/manifest", get(api::manifest))
        .route("/skills/:name/versions", get(api::versions))
        .route("/skills/:name/archive", post(api::archive))
        .route("/skills/:name/rollback", post(api::rollback))
        .route("/proposals", get(api::proposals).post(api::propose))
        .route("/proposals/:id", get(api::review))
        .route("/proposals/:id/publish", post(api::publish))
        .route("/proposals/:id/reject", post(api::reject))
        .route("/export", get(api::export))
        .route("/imports", get(api::import_sources).post(api::import))
        .route("/imports/preview", post(api::import_preview))
        .route("/imports/:id/sync", post(api::import_sync))
        .route("/imports/:id/pending", get(api::import_pending))
        .route("/imports/:id/publish", post(api::import_publish))
        .route("/imported/:id/:name", get(api::read_imported))
        .route("/imported/:id/:name/rollback", post(api::rollback_imported))
        .route("/skills/:name/run/:action", post(api::run_script))
        .route("/runs", get(api::runs))
        .with_state(svc)
}
