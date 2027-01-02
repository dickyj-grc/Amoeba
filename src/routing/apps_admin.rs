//! HTTP handlers for `/admin/apps` — install, list, and uninstall Amoeba App
//! Packages. These routes are gated by the same admin role middleware as
//! `/admin/users`.

use crate::apps::build::{
    BuildProgress, BuildRequest, BuildState, BuildStatus, build_image, validate_image_name,
};
use crate::apps::by_name;
use crate::apps::library::{self, LibraryEntry};
use crate::apps::manager::{AppManager, AppManagerError, spawn_readiness_probe};
use crate::apps::schema::{InstallValues, PolicyPatch};
use crate::apps::state::{AppLifecycleSnapshot, AppLifecycleState};
use crate::auth::issued::{IssuedToken, now_secs};
use crate::config::schema::{AppInterface, AppOverrides, AppSource};
use crate::routing::operation::scoped_role;
use crate::state::AppState;
use axum::{
    Json,
    body::Bytes,
    extract::{Multipart, Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Response body returned after a successful install.
#[derive(Serialize)]
pub struct InstallResponse {
    pub name: String,
    pub version: String,
    pub description: String,
    pub state: AppLifecycleSnapshot,
}

pub async fn install_app(
    State(state): State<Arc<AppState>>,
    claims: axum::extract::Extension<crate::auth::Claims>,
    mut multipart: Multipart,
) -> Result<(StatusCode, Json<InstallResponse>), (StatusCode, String)> {
    let mut package_bytes: Option<Bytes> = None;
    let mut values: InstallValues = InstallValues::default();

    while let Some(field) = multipart.next_field().await.map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("failed to read multipart field: {e}"),
        )
    })? {
        let name = field.name().unwrap_or_default().to_string();
        let data = field.bytes().await.map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("failed to read field bytes: {e}"),
            )
        })?;

        match name.as_str() {
            "package" => package_bytes = Some(data),
            "values" => {
                values = serde_json::from_slice(&data)
                    .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid values JSON: {e}")))?;
            }
            _ => {}
        }
    }

    let package_bytes = package_bytes.ok_or((
        StatusCode::BAD_REQUEST,
        "missing 'package' field".to_string(),
    ))?;

    values.source = Some(AppSource {
        kind: "package".into(),
        id: None,
        version: None,
    });
    set_installer(&mut values, &claims);
    install_package(&state, &package_bytes, values).await
}

/// Installs a package zip, then reloads the catalog and starts the readiness
/// probe. Shared by uploads and app library installs.
async fn install_package(
    state: &Arc<AppState>,
    package: &[u8],
    values: InstallValues,
) -> Result<(StatusCode, Json<InstallResponse>), (StatusCode, String)> {
    let manager = app_manager(state);
    let before = state.catalog.load();
    let manifest = manager
        .install(package, values)
        .await
        .map_err(map_manager_error)?;

    let app_name = manifest.service_name().to_string();
    reload_catalog(state);
    note_catalog_change(state, &before, &app_name);
    let app_state = Arc::new(AppLifecycleState::installed());
    state.set_app_state(&app_name, app_state.clone());
    spawn_readiness_probe(state.clone(), app_name.clone(), "install");

    Ok((
        StatusCode::CREATED,
        Json(InstallResponse {
            name: app_name,
            version: manifest.version.clone(),
            description: manifest.description.clone(),
            state: app_state.snapshot(),
        }),
    ))
}

/// Every app in the library, for the console's search.
pub async fn list_library() -> Json<Vec<LibraryEntry>> {
    Json(library::entries())
}

pub async fn get_library_entry(
    Path(id): Path<String>,
) -> Result<Json<LibraryEntry>, (StatusCode, String)> {
    library::entry(&id).map(Json).ok_or((
        StatusCode::NOT_FOUND,
        format!("no app '{id}' in the library"),
    ))
}

#[derive(Debug, Deserialize, Default)]
pub struct LibraryInstallRequest {
    /// Service name; defaults to the app's own.
    pub name: Option<String>,
    /// Overrides the app's `public` setting.
    pub public: Option<bool>,
    #[serde(default, flatten)]
    pub values: InstallValues,
}

/// Installs a library app with the installer's name, public choice and
/// values, exactly as if its package had been uploaded.
pub async fn install_from_library(
    State(state): State<Arc<AppState>>,
    claims: axum::extract::Extension<crate::auth::Claims>,
    Path(id): Path<String>,
    Json(body): Json<LibraryInstallRequest>,
) -> Result<(StatusCode, Json<InstallResponse>), (StatusCode, String)> {
    if let Some(name) = body.name.as_deref() {
        validate_image_name(name).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    }
    let package = library::package_zip(&id, body.name.as_deref(), body.public).map_err(|e| {
        let status = if e.starts_with("no app") {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        (status, e)
    })?;
    let mut values = body.values;
    values.source = Some(AppSource {
        kind: "library".into(),
        id: Some(id),
        version: None,
    });
    set_installer(&mut values, &claims);
    install_package(&state, &package, values).await
}

#[derive(Debug, Deserialize)]
pub struct ByNamePreviewRequest {
    /// `io.github.owner/server`, `npm:<pkg>`, `pypi:<pkg>` or a bare npm name.
    pub query: String,
    /// Service name; defaults to one derived from the package.
    pub name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ByNameInstallRequest {
    pub query: String,
    pub name: Option<String>,
    pub public: Option<bool>,
    #[serde(default, flatten)]
    pub values: InstallValues,
}

fn by_name_error(e: by_name::ResolveError) -> (StatusCode, String) {
    let status = match &e {
        by_name::ResolveError::BadRequest(_) => StatusCode::BAD_REQUEST,
        by_name::ResolveError::NotFound(_) => StatusCode::NOT_FOUND,
        by_name::ResolveError::Unsupported(_) => StatusCode::UNPROCESSABLE_ENTITY,
        by_name::ResolveError::Upstream(_) => StatusCode::BAD_GATEWAY,
    };
    (status, e.to_string())
}

async fn resolve_by_name(
    state: &AppState,
    query: &str,
    name: Option<&str>,
) -> Result<by_name::Resolved, (StatusCode, String)> {
    let query = by_name::parse_query(query).map_err(by_name_error)?;
    let sources = state
        .package_sources
        .get()
        .cloned()
        .unwrap_or_else(by_name::PackageSources::from_env);
    by_name::resolve(&sources, &query, name)
        .await
        .map_err(by_name_error)
}

/// Looks up an MCP Registry server, npm package or PyPI package and returns
/// the manifest an install would use, pinned to an exact version, with the
/// settings and secrets to fill in. Installs nothing.
pub async fn preview_by_name(
    State(state): State<Arc<AppState>>,
    Json(body): Json<ByNamePreviewRequest>,
) -> Result<Json<by_name::Resolved>, (StatusCode, String)> {
    resolve_by_name(&state, &body.query, body.name.as_deref())
        .await
        .map(Json)
}

// @lat: [[install-by-name#Routes and access]]
/// Installs an MCP server by name. The manifest is generated here again from
/// the name, never taken from the caller, so a caller cannot widen the
/// sandbox; the install then runs exactly like a library install, with the
/// same owner checks for a `deployer`.
pub async fn install_by_name(
    State(state): State<Arc<AppState>>,
    claims: axum::extract::Extension<crate::auth::Claims>,
    Json(body): Json<ByNameInstallRequest>,
) -> Result<(StatusCode, Json<InstallResponse>), (StatusCode, String)> {
    let resolved = resolve_by_name(&state, &body.query, body.name.as_deref()).await?;
    let mut resolved_manifest = resolved.manifest.clone();
    if body.public.is_some() {
        resolved_manifest = library::customize(&resolved_manifest, None, body.public)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    }
    let package = by_name::Resolved {
        manifest: resolved_manifest,
        ..resolved.clone()
    }
    .package_zip()
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let mut values = body.values;
    values.source = Some(resolved.app_source());
    set_installer(&mut values, &claims);
    install_package(&state, &package, values).await
}

/// Records who installs, and limits a caller with only the `deployer` role
/// to replacing its own apps.
fn set_installer(values: &mut InstallValues, claims: &crate::auth::Claims) {
    values.deployed_by = Some(claims.sub.clone());
    values.deployer_only = !crate::auth::middleware::has_admin_rights(claims);
}

#[derive(Serialize)]
pub struct AppsListResponse {
    pub apps: Vec<String>,
}

pub async fn list_apps(
    State(state): State<Arc<AppState>>,
    claims: axum::extract::Extension<crate::auth::Claims>,
) -> Result<Json<AppsListResponse>, (StatusCode, String)> {
    let manager = app_manager(&state);
    let mut apps = manager.list_installed().map_err(map_manager_error)?;
    // A deployer sees only the apps it deployed.
    if !crate::auth::middleware::has_admin_rights(&claims) {
        let catalog = state.catalog.load();
        apps.retain(|name| {
            catalog
                .services
                .get(name)
                .is_some_and(|s| s.deployed_by.as_deref() == Some(claims.sub.as_str()))
        });
    }
    Ok(Json(AppsListResponse { apps }))
}

#[derive(Serialize)]
pub struct AppStatusResponse {
    pub name: String,
    pub external: bool,
    pub state: AppLifecycleSnapshot,
    pub runtime: AppRuntimeStatus,
    /// How to call the app, from its package.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interface: Option<AppInterface>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<AppSource>,
    /// Current permissions, public, memory, CPU and idle time, every field
    /// set; what `PATCH /admin/apps/<name>/settings` changes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<AppOverrides>,
    /// The settings changed from the manifest's, kept across reinstalls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overrides: Option<AppOverrides>,
    /// An MCP app's pinned tools: approved names, and those blocked because
    /// they are new or changed since.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolsStatus>,
}

#[derive(Serialize)]
pub struct ToolsStatus {
    pub approved: Vec<String>,
    pub changed: Vec<String>,
}

impl From<&crate::config::schema::ToolPins> for ToolsStatus {
    fn from(pins: &crate::config::schema::ToolPins) -> Self {
        ToolsStatus {
            approved: pins.approved.keys().cloned().collect(),
            changed: pins.changed.keys().cloned().collect(),
        }
    }
}

/// What the gateway knows about the running workload.
#[derive(Serialize)]
pub struct AppRuntimeStatus {
    /// `true` after the gateway started it, `false` after it scaled it to
    /// zero, `null` when it has done neither since it started.
    pub running: Option<bool>,
    pub active_requests: u64,
    /// Unix seconds of the last proxied request; absent before the first.
    pub last_request_at: Option<u64>,
    /// The port the gateway sends traffic to.
    pub port: u16,
    pub public: bool,
    /// Unix seconds when the gateway will scale the app to zero if no request
    /// comes; absent when nothing is counting down.
    pub sleeps_at: Option<u64>,
    /// An MCP task is running or its result is uncollected, so the app stays up.
    pub held_by_task: bool,
    /// Unix seconds when the cold start now running began; absent when the
    /// app is not starting.
    pub starting_since: Option<u64>,
    /// How long a start waits for the port before it counts as not ready:
    /// the app's `placement.startup_timeout_seconds`, else the gateway default.
    pub startup_timeout_seconds: u64,
    /// The gateway's clock, so the console can correct for its own.
    pub now: u64,
}

pub async fn get_app_status(
    State(state): State<Arc<AppState>>,
    Path(app_name): Path<String>,
) -> Result<Json<AppStatusResponse>, (StatusCode, String)> {
    let manager = app_manager(&state);
    let apps = manager.list_installed().map_err(map_manager_error)?;
    if !apps.contains(&app_name) {
        return Err((
            StatusCode::NOT_FOUND,
            format!("app '{app_name}' is not installed"),
        ));
    }

    Ok(Json(app_status(&state, app_name)))
}

/// Read suggestions and refresh typed MCP definitions without approving them.
pub async fn get_access_catalog(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    headers: axum::http::HeaderMap,
) -> Result<impl axum::response::IntoResponse, (StatusCode, &'static str)> {
    let source = access_catalog_source(&state, &name)?;
    let mut review = None;
    let mut invalid = Vec::new();
    let resources = match source {
        Some(source) => {
            let typed = state
                .catalog
                .load()
                .services
                .get(&name)
                .is_some_and(super::catalog_mcp::uses_catalog);
            match read_access_catalog(&state, &name, &source, &headers).await {
                Ok(resources) => {
                    invalid = crate::config::access_catalog::catalog_diagnostics(&resources);
                    if typed {
                        let tools = super::catalog_mcp::eligible_definitions(&source, &resources);
                        review = Some(super::catalog_mcp::revision(&tools));
                        state.tool_index.replace(&name, tools);
                    }
                    Some(resources)
                }
                Err(error) => {
                    if typed {
                        state.tool_index.forget(&name);
                    }
                    return Err(error);
                }
            }
        }
        None => None,
    };
    Ok((
        [("cache-control", "no-store")],
        Json(serde_json::json!({"resources": resources, "invalid": invalid, "mcp_review": review})),
    ))
}

fn access_catalog_source(
    state: &AppState,
    name: &str,
) -> Result<Option<Arc<crate::config::access_catalog::CatalogSource>>, (StatusCode, &'static str)> {
    Ok(state
        .catalog
        .load()
        .services
        .get(name)
        .ok_or((StatusCode::NOT_FOUND, "Unknown service"))?
        .catalog
        .clone())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterExternal {
    pub name: String,
    pub external: crate::config::schema::ExternalUpstream,
    pub catalog: Option<Arc<crate::config::access_catalog::CatalogSource>>,
    pub template: Option<String>,
    #[serde(default)]
    pub secrets: std::collections::HashMap<String, String>,
}

pub async fn odoo_catalog_template() -> Json<serde_json::Value> {
    Json(odoo_template())
}

fn odoo_template() -> serde_json::Value {
    serde_json::from_str(include_str!("../../library/odoo-json2.template.json"))
        .expect("bundled Odoo catalog template is valid JSON")
}

pub async fn register_external(
    State(state): State<Arc<AppState>>,
    Json(input): Json<RegisterExternal>,
) -> Result<StatusCode, (StatusCode, String)> {
    use crate::config::access_catalog::{CatalogSource, QueryMethod};
    let mut config = match (input.template.as_deref(), input.catalog.as_deref()) {
        (Some("odoo-json2"), None) => odoo_template(),
        (None, source) => {
            let mut config = serde_json::json!({"catalog":source});
            // Connecting explicitly grants only administrative introspection,
            // never the actual resource operations proposed by it.
            let introspection = match source {
                Some(CatalogSource::Query { request, .. }) => Some((
                    &request.path,
                    match request.method {
                        QueryMethod::Get => "GET",
                        QueryMethod::Post => "POST",
                    },
                )),
                Some(
                    CatalogSource::Openapi {
                        path: Some(path), ..
                    }
                    | CatalogSource::Endpoint { path },
                ) => Some((path, "GET")),
                _ => None,
            };
            if let Some((path, method)) = introspection {
                config["operation_rules"] = serde_json::json!([{"operation":"catalog.read","match_type":"path",
                    "path":path,"values":[method]}]);
                config["permissions"] = serde_json::json!({"catalog.read":["admin"]});
            }
            config
        }
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                "Choose one supported template or catalog source".into(),
            ));
        }
    };
    config["external"] = serde_json::json!(input.external);
    let service: crate::config::schema::ServiceConfig =
        serde_json::from_value(config).map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                "Invalid external service configuration".into(),
            )
        })?;
    app_manager(&state)
        .register_external(&input.name, service, input.secrets)
        .await
        .map_err(map_manager_error)?;
    reload_catalog(&state);
    Ok(StatusCode::CREATED)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogPreview {
    pub source: crate::config::access_catalog::CatalogSource,
    pub fixture: Option<serde_json::Value>,
}

/// Lets an admin check a draft against a fixture without connecting to an
/// unregistered service or saving any configuration.
pub async fn preview_catalog(
    Json(input): Json<CatalogPreview>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    use crate::config::access_catalog::{CatalogSource, openapi_resources};
    let invalid = |message| (StatusCode::BAD_REQUEST, message);
    input.source.validate("preview").map_err(invalid)?;
    let resources = match (&input.source, input.fixture.as_ref()) {
        (CatalogSource::Query { .. }, Some(fixture)) => input.source.map_query("preview", fixture),
        (CatalogSource::Openapi { spec, .. }, fixture) => fixture
            .or(spec.as_ref())
            .ok_or_else(|| "Supply an OpenAPI fixture or bundled spec".into())
            .and_then(|spec| openapi_resources("preview", spec)),
        _ => Err("Preview accepts Query or OpenAPI with sample JSON".into()),
    }
    .map_err(invalid)?;
    let diagnostics = crate::config::access_catalog::catalog_diagnostics(&resources);
    Ok(Json(
        serde_json::json!({"resources": resources, "invalid": diagnostics}),
    ))
}

pub async fn update_access_catalog_grants(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    headers: axum::http::HeaderMap,
    Json(grants): Json<Vec<crate::config::access_catalog::CatalogGrant>>,
) -> Result<StatusCode, (StatusCode, String)> {
    if grants.is_empty() || grants.len() > 128 {
        return Err((StatusCode::BAD_REQUEST, "Send 1–128 catalog edits".into()));
    }
    let error_text = |(status, message): (StatusCode, &'static str)| (status, message.to_string());
    let source = access_catalog_source(&state, &name)
        .map_err(error_text)?
        .ok_or((
            StatusCode::NOT_FOUND,
            "Service has no access catalog".into(),
        ))?;
    if grants.iter().any(|grant| grant.resource.is_some()) {
        let resources = read_access_catalog(&state, &name, &source, &headers)
            .await
            .map_err(error_text)?;
        for grant in &grants {
            if let Some(id) = &grant.resource
                && !resources
                    .iter()
                    .any(|resource| resource.id == *id && resource.actions.contains(&grant.action))
            {
                return Err((
                    StatusCode::CONFLICT,
                    "A catalog suggestion changed; reopen settings".into(),
                ));
            }
        }
        let invalid = crate::config::access_catalog::catalog_diagnostics(&resources);
        for grant in &grants {
            if let Some(item) = invalid.iter().find(|item| {
                grant.resource.as_deref() == Some(item.resource.as_str())
                    && item.action == grant.action.id
            }) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!(
                        "Catalog action '{}/{}' ({} {}) cannot be granted: {}",
                        item.resource,
                        item.action,
                        item.methods.join(","),
                        item.path.as_deref().unwrap_or("-"),
                        item.reason
                    ),
                ));
            }
        }
    }
    app_manager(&state)
        .update_catalog_grants(&name, &source, grants)
        .await
        .map_err(map_manager_error)?;
    reload_catalog(&state);
    Ok(StatusCode::NO_CONTENT)
}

async fn read_access_catalog(
    state: &Arc<AppState>,
    name: &str,
    source: &crate::config::access_catalog::CatalogSource,
    headers: &axum::http::HeaderMap,
) -> Result<Vec<crate::config::access_catalog::CatalogResource>, (StatusCode, &'static str)> {
    use crate::config::access_catalog::{
        CatalogDocument, CatalogSource, QueryMethod, openapi_resources, validate_resources,
    };
    use axum::{
        body::{Body, to_bytes},
        http::{Request, header},
    };

    use super::proxy::CatalogFetch;
    let (path, method, body, intent) = match source {
        CatalogSource::Static { resources } => return Ok(resources.clone()),
        CatalogSource::Endpoint { path } => (path, "GET", None, CatalogFetch::Read),
        CatalogSource::Query { request, .. } => (
            &request.path,
            match request.method {
                QueryMethod::Get => "GET",
                QueryMethod::Post => "POST",
            },
            request.body.as_ref(),
            CatalogFetch::Query,
        ),
        CatalogSource::Openapi {
            spec: Some(spec), ..
        } => {
            return openapi_resources(name, spec)
                .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid bundled OpenAPI spec"));
        }
        CatalogSource::Openapi {
            path: Some(path), ..
        } => (path, "GET", None, CatalogFetch::Read),
        CatalogSource::Openapi { .. } => {
            return Err((StatusCode::BAD_REQUEST, "Missing OpenAPI spec"));
        }
        CatalogSource::Mcp => {
            let snapshot = state.catalog.load();
            let service = snapshot
                .services
                .get(name)
                .ok_or((StatusCode::NOT_FOUND, "Unknown service"))?;
            let resources = crate::config::access_catalog::mcp_resources(
                name,
                service.tools.as_ref(),
                state.tool_index.service_tools(name),
            );
            return Ok(resources);
        }
    };
    let path = path.trim_start_matches('/');
    let mut request = Request::builder()
        .method(method)
        .uri(format!("/{path}"))
        .header(header::ACCEPT, "application/json");
    if let Some(auth) = headers.get(header::AUTHORIZATION) {
        request = request.header(header::AUTHORIZATION, auth);
    }
    if body.is_some() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let mut request = request
        .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))
        .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid catalog path"))?;
    request.extensions_mut().insert(intent);
    let document = tokio::time::timeout(std::time::Duration::from_secs(45), async {
        let response = super::proxy::proxy_handler(
            State(state.clone()),
            Path((name.to_string(), path.to_string())),
            None,
            request,
        )
        .await
        .map_err(|status| (status, "Catalog proxy rejected the request"))?;
        if !response.status().is_success() {
            let status = response.status();
            return Err((
                if status == StatusCode::SERVICE_UNAVAILABLE {
                    status
                } else {
                    StatusCode::BAD_GATEWAY
                },
                "Catalog endpoint did not return suggestions",
            ));
        }
        let body = to_bytes(response.into_body(), 256 * 1024)
            .await
            .map_err(|_| {
                (
                    StatusCode::BAD_GATEWAY,
                    "Catalog response is too large or incomplete",
                )
            })?;
        let resources = match source {
            CatalogSource::Query { .. } => serde_json::from_slice(&body)
                .map_err(|_| "Invalid catalog response".to_string())
                .and_then(|value| source.map_query(name, &value)),
            CatalogSource::Openapi { .. } => serde_json::from_slice(&body)
                .map_err(|_| "Invalid OpenAPI response".to_string())
                .and_then(|spec| openapi_resources(name, &spec)),
            _ => serde_json::from_slice::<CatalogDocument>(&body)
                .map_err(|_| "Invalid catalog response".to_string())
                .map(|document| document.resources),
        }
        .map_err(|_| (StatusCode::BAD_GATEWAY, "Invalid catalog suggestions"))?;
        validate_resources(name, &resources)
            .map_err(|_| (StatusCode::BAD_GATEWAY, "Invalid catalog suggestions"))?;
        Ok(resources)
    })
    .await
    .map_err(|_| (StatusCode::GATEWAY_TIMEOUT, "Catalog endpoint timed out"))??;
    Ok(document)
}

/// Lifecycle state plus what the gateway knows about the running workload.
fn app_status(state: &AppState, app_name: String) -> AppStatusResponse {
    let snapshot = state
        .app_state(&app_name)
        .map(|s| s.snapshot())
        .unwrap_or_else(|| AppLifecycleState::installed().snapshot());

    let service = state.catalog.load().services.get(&app_name).cloned();
    let runtime = state.runtime_states.load().get(&app_name).cloned();
    let now = crate::lifecycle::container::now_unix();
    let running = runtime.as_ref().and_then(|r| r.is_running());
    let active_requests = runtime
        .as_ref()
        .map_or(0, |r| r.active_connections.load(Ordering::Relaxed));
    let held_by_task = running == Some(true) && state.tasks.holds(&app_name, now);
    let sleeps_at = runtime.as_ref().and_then(|r| {
        crate::lifecycle::container::sleeps_at(
            running,
            active_requests,
            r.last_accessed_unix.load(Ordering::Relaxed),
            service.as_ref().and_then(|s| s.placement.cooldown_seconds),
            held_by_task,
        )
    });
    let runtime = AppRuntimeStatus {
        running,
        active_requests,
        last_request_at: runtime
            .as_ref()
            .filter(|r| r.has_activated.load(Ordering::Relaxed))
            .map(|r| r.last_accessed_unix.load(Ordering::Relaxed)),
        port: service.as_ref().map_or(0, |s| s.placement.port),
        public: service.as_ref().is_some_and(|s| s.public),
        sleeps_at,
        held_by_task,
        starting_since: runtime.as_ref().and_then(|r| r.starting_since()),
        startup_timeout_seconds: crate::lifecycle::container::readiness_budget(
            service
                .as_ref()
                .and_then(|s| s.placement.startup_timeout_seconds),
        )
        .as_secs(),
        now,
    };

    AppStatusResponse {
        name: app_name,
        external: service
            .as_ref()
            .is_some_and(|service| service.external.is_some()),
        state: snapshot,
        runtime,
        settings: service.as_ref().map(AppOverrides::current),
        source: service.as_ref().and_then(|s| s.source.clone()),
        overrides: service.as_ref().and_then(|s| s.overrides.clone()),
        tools: service
            .as_ref()
            .and_then(|s| s.tools.as_ref())
            .map(ToolsStatus::from),
        interface: service.and_then(|s| s.interface),
    }
}

pub async fn uninstall_app(
    State(state): State<Arc<AppState>>,
    Path(app_name): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let manager = app_manager(&state);
    let orgs: Vec<String> = state
        .catalog
        .load()
        .services
        .get(&app_name)
        .map(|s| {
            crate::apps::manager::orgs_of(s)
                .into_iter()
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    manager
        .uninstall(&app_name)
        .await
        .map_err(map_manager_error)?;
    reload_catalog(&state);
    let orgs: Vec<&str> = orgs.iter().map(String::as_str).collect();
    crate::ledger::note_lifecycle(
        state.ledger.get(),
        crate::ledger::LifecycleEvent::new(&app_name, &orgs, "app.uninstall", "completed")
            .cause("catalog_updated"),
    );

    // Remove the lifecycle state so the app no longer appears ready.
    state.remove_app_state(&app_name);
    state.tasks.forget(&app_name);
    state.tool_index.forget(&app_name);

    Ok(StatusCode::NO_CONTENT)
}

pub async fn update_app_policy(
    State(state): State<Arc<AppState>>,
    Path(app_name): Path<String>,
    Json(patch): Json<PolicyPatch>,
) -> Result<Json<AppStatusResponse>, (StatusCode, String)> {
    let manager = app_manager(&state);
    manager
        .update_policy(&app_name, patch)
        .await
        .map_err(map_manager_error)?;
    reload_catalog(&state);
    Ok(Json(app_status(&state, app_name)))
}

/// `GET /admin/apps/<name>/tools`: the pinned tools and any blocked changes.
pub async fn get_app_tools(
    State(state): State<Arc<AppState>>,
    Path(app_name): Path<String>,
) -> Result<Json<ToolsStatus>, (StatusCode, String)> {
    let catalog = state.catalog.load();
    let service = catalog.services.get(&app_name).ok_or((
        StatusCode::NOT_FOUND,
        format!("app '{app_name}' is not installed"),
    ))?;
    let pins = service.tools.clone().unwrap_or_default();
    Ok(Json(ToolsStatus::from(&pins)))
}

/// `POST /admin/apps/<name>/tools/approve`: reads the app's current tool list
/// (starting it if needed) and approves it as is.
pub async fn approve_app_tools(
    State(state): State<Arc<AppState>>,
    Path(app_name): Path<String>,
    headers: axum::http::HeaderMap,
) -> Result<Json<ToolsStatus>, (StatusCode, String)> {
    let service = state
        .catalog
        .load()
        .services
        .get(&app_name)
        .cloned()
        .ok_or((
            StatusCode::NOT_FOUND,
            format!("app '{app_name}' is not installed"),
        ))?;
    if super::catalog_mcp::uses_catalog(&service) {
        let source = service
            .catalog
            .as_ref()
            .expect("catalog service has source");
        let resources = read_access_catalog(&state, &app_name, source, &headers)
            .await
            .map_err(|(status, message)| (status, message.to_string()))?;
        let tools = super::catalog_mcp::eligible_definitions(source, &resources);
        let revision = super::catalog_mcp::revision(&tools);
        if headers
            .get("x-amoeba-catalog-review")
            .and_then(|value| value.to_str().ok())
            != Some(revision.as_str())
        {
            return Err((
                StatusCode::CONFLICT,
                "Catalog tools changed; reopen Settings and review the current definitions".into(),
            ));
        }
        let pins = crate::config::schema::ToolPins {
            approved: tools
                .iter()
                .map(|tool| (tool.name.clone(), tool.fingerprint.clone()))
                .collect(),
            changed: Default::default(),
        };
        app_manager(&state)
            .set_tool_pins(&app_name, pins.clone())
            .await
            .map_err(map_manager_error)?;
        state.tool_index.replace(&app_name, tools);
        reload_catalog(&state);
        return Ok(Json(ToolsStatus::from(&pins)));
    }
    let pins = crate::apps::tools::approve(&state, &app_name)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
    tracing::info!(app = %app_name, tools = pins.approved.len(), "admin approved the MCP tool list");
    Ok(Json(ToolsStatus::from(&pins)))
}

/// Changes an app's settings. Memory and CPU need a new container, so a
/// running one is stopped; the next request starts it with the new limits.
pub async fn update_app_settings(
    State(state): State<Arc<AppState>>,
    Path(app_name): Path<String>,
    Json(settings): Json<AppOverrides>,
) -> Result<Json<AppStatusResponse>, (StatusCode, String)> {
    let manager = app_manager(&state);
    let restart = manager
        .update_settings(&app_name, settings)
        .await
        .map_err(map_manager_error)?;
    reload_catalog(&state);
    if restart {
        restart_on_next_request(&state, &app_name).await;
    }
    Ok(Json(app_status(&state, app_name)))
}

/// Records what an install did to the catalog: a new app (`app.install`),
/// a new version of the same app (`app.upgrade`, versions from the package
/// manifests), or another app taking the name (`app.replace`). This is the
/// catalog change only; the new version runs after the start and ready
/// events that follow. There is no application rollback operation.
fn note_catalog_change(
    state: &AppState,
    before: &crate::config::schema::ServiceCatalog,
    app_name: &str,
) {
    let after = crate::config::watcher::load_catalog(&state.catalog_path).ok();
    let Some(new) = after.as_ref().and_then(|c| c.services.get(app_name)) else {
        return;
    };
    let orgs = crate::apps::manager::orgs_of(new);
    let old = before.services.get(app_name);
    let version = |s: &crate::config::schema::ServiceConfig| {
        s.source.as_ref().and_then(|src| src.version.clone())
    };
    let same_app = old.is_some_and(|o| match (&o.source, &new.source) {
        (Some(a), Some(b)) => a.same_app(b),
        _ => false,
    });
    let kind = match (old, same_app) {
        (None, _) => "app.install",
        (Some(_), true) => "app.upgrade",
        (Some(_), false) => "app.replace",
    };
    let from = old.and_then(version);
    let to = version(new);
    crate::ledger::note_lifecycle(
        state.ledger.get(),
        crate::ledger::LifecycleEvent::new(app_name, &orgs, kind, "completed")
            .cause("catalog_updated")
            .versions(from.as_deref(), to.as_deref()),
    );
}

/// Stops the app's container, if running, so the next request starts it
/// again (recreated, since its spec changed).
pub(crate) async fn restart_on_next_request(state: &AppState, app_name: &str) {
    let driver = state.drivers.load().get(app_name).cloned();
    let runtime = state.runtime_states.load().get(app_name).cloned();
    let (Some(driver), Some(runtime)) = (driver, runtime) else {
        return;
    };
    if runtime.is_running() == Some(false) {
        return;
    }
    let orgs: Vec<String> = state
        .catalog
        .load()
        .services
        .get(app_name)
        .map(|s| {
            crate::apps::manager::orgs_of(s)
                .into_iter()
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    crate::lifecycle::reaper::stop_recorded(
        state.ledger.get(),
        app_name,
        &orgs,
        "settings_changed",
        || async {
            match driver.stop().await {
                // The proxy starts a workload it knows is stopped on the next request.
                Ok(()) => {
                    runtime.mark_stopped();
                    true
                }
                Err(e) => {
                    tracing::warn!(app = %app_name, "settings saved but stop failed: {e}");
                    false
                }
            }
        },
    )
    .await;
}

/// Default lifetime of a service token, kept short for one-off testing.
const DEFAULT_TOKEN_TTL: Duration = Duration::from_secs(60 * 60);
const MIN_TOKEN_TTL: Duration = Duration::from_secs(60);
/// AI clients keep the token in their config, so allow up to a year.
const MAX_TOKEN_TTL: Duration = Duration::from_secs(366 * 24 * 60 * 60);
const MAX_TOKEN_LABEL_CHARS: usize = 100;

#[derive(Debug, Deserialize, Default)]
pub struct ServiceTokenRequest {
    pub org_id: Option<String>,
    /// Lifetime in seconds; 1 minute to 366 days. Defaults to 1 hour.
    pub ttl_seconds: Option<u64>,
    /// Where the token is used, e.g. "Cursor on laptop". Shown in the list.
    pub label: Option<String>,
    /// Lets the token set the main request ID with its `x-request-id`, for a
    /// trusted workflow service. Only an admin may ask for it.
    #[serde(default)]
    pub request_id_authority: bool,
}

#[derive(Serialize)]
pub struct ServiceTokenResponse {
    pub token: String,
    pub org_id: Option<String>,
    pub role: String,
    pub service: String,
    pub jti: String,
    pub label: String,
    /// Unix seconds.
    pub expires_at: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub request_id_authority: bool,
}

/// Checks the requested lifetime and label before anything is signed.
fn token_options(body: &ServiceTokenRequest) -> Result<(Duration, String), (StatusCode, String)> {
    let ttl = body
        .ttl_seconds
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_TOKEN_TTL);
    if !(MIN_TOKEN_TTL..=MAX_TOKEN_TTL).contains(&ttl) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "ttl_seconds must be between {} and {}",
                MIN_TOKEN_TTL.as_secs(),
                MAX_TOKEN_TTL.as_secs()
            ),
        ));
    }
    let label = body.label.as_deref().unwrap_or("").trim().to_string();
    if label.chars().count() > MAX_TOKEN_LABEL_CHARS || label.chars().any(char::is_control) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("label must be at most {MAX_TOKEN_LABEL_CHARS} printable characters"),
        ));
    }
    Ok((ttl, label))
}

/// Mints a JWT whose only role is `mcp:<service>`. The service policy still
/// has to grant that role; this does not widen access by itself. The token is
/// returned once; only its metadata is recorded, for listing and revoking.
///
/// A deployer may issue a token for its own app, but only an admin may issue
/// one with `request_id_authority`: that token decides the request IDs other
/// systems correlate on.
pub async fn issue_service_token(
    State(state): State<Arc<AppState>>,
    Path(app_name): Path<String>,
    caller: axum::extract::Extension<crate::auth::Claims>,
    Json(body): Json<ServiceTokenRequest>,
) -> Result<Json<ServiceTokenResponse>, (StatusCode, String)> {
    if body.request_id_authority && !crate::auth::middleware::has_admin_rights(&caller) {
        return Err((
            StatusCode::FORBIDDEN,
            "only an admin may issue a token with request_id_authority".into(),
        ));
    }
    let manager = app_manager(&state);
    let service = manager.get_service(&app_name).map_err(map_manager_error)?;
    let (ttl, label) = token_options(&body)?;
    let org_id = token_org(&service, body.org_id)?;
    let role = scoped_role(&app_name);
    let (token, claims) = state
        .jwt_engine
        // Marked `service`, so it can never mint a personal token.
        .issue_service_token(
            &role,
            org_id.as_deref(),
            std::slice::from_ref(&role),
            ttl,
            body.request_id_authority,
        )
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let expires_at = claims.exp as u64;
    state
        .issued_tokens
        .record(IssuedToken {
            jti: claims.jti.clone(),
            service: app_name.clone(),
            label: label.clone(),
            org_id: org_id.clone(),
            role: role.clone(),
            issued_at: now_secs(),
            expires_at,
            sub: None,
            kind: None,
            request_id_authority: claims.request_id_authority,
        })
        .await;

    Ok(Json(ServiceTokenResponse {
        token,
        org_id,
        role,
        service: app_name,
        jti: claims.jti,
        label,
        expires_at,
        request_id_authority: claims.request_id_authority,
    }))
}

/// Unexpired tokens issued for a service, metadata only.
pub async fn list_service_tokens(
    State(state): State<Arc<AppState>>,
    Path(app_name): Path<String>,
) -> Result<Json<Vec<IssuedToken>>, (StatusCode, String)> {
    app_manager(&state)
        .get_service(&app_name)
        .map_err(map_manager_error)?;
    Ok(Json(state.issued_tokens.list(&app_name).await))
}

/// Revokes one issued token by `jti`. The revocation is persisted, so the
/// token stays rejected until it would have expired anyway.
pub async fn revoke_service_token(
    State(state): State<Arc<AppState>>,
    Path((app_name, jti)): Path<(String, String)>,
) -> Result<StatusCode, (StatusCode, String)> {
    let Some(store) = &state.revocation_store else {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "revocation is not configured".into(),
        ));
    };
    if state.issued_tokens.remove(&app_name, &jti).await.is_none() {
        return Err((
            StatusCode::NOT_FOUND,
            format!("no token '{jti}' for service '{app_name}'"),
        ));
    }
    store.revoke(jti).await;
    Ok(StatusCode::NO_CONTENT)
}

fn token_org(
    service: &crate::config::schema::ServiceConfig,
    requested: Option<String>,
) -> Result<Option<String>, (StatusCode, String)> {
    if let Some(by_org) = &service.tenant_permissions {
        let org = requested.ok_or((
            StatusCode::BAD_REQUEST,
            "org_id is required for a multi-tenant service".into(),
        ))?;
        if !by_org.contains_key(&org) {
            return Err((
                StatusCode::FORBIDDEN,
                format!("org '{org}' is not on this service"),
            ));
        }
        return Ok(Some(org));
    }
    if let Some(tenant) = &service.tenant {
        if let Some(requested) = &requested
            && requested != tenant
        {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("service is bound to tenant '{tenant}'"),
            ));
        }
        return Ok(Some(tenant.clone()));
    }
    Ok(requested)
}

#[derive(Serialize)]
pub struct BuildResponse {
    pub image: String,
    pub log: Vec<String>,
}

#[derive(Serialize)]
pub struct BuildErrorResponse {
    pub error: String,
    pub log: Vec<String>,
}

/// Marks a build cancelled when the request running it goes away early (the
/// client disconnected), so the status endpoint does not report it running
/// forever. Dropping the build future also kills its command.
struct FinishOnDrop(Arc<BuildProgress>);

impl Drop for FinishOnDrop {
    fn drop(&mut self) {
        self.0.finish(BuildState::Cancelled);
    }
}

/// Builds an image for `name` from a Git repository or a Dockerfile and
/// returns its tag, which the caller then installs as an image app. Bad input
/// is 400; a build already running for `name` is 409; a failed clone or build
/// is 422 with the build log. Progress is visible meanwhile through
/// [`build_status`].
pub async fn build_app_image(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Json(request): Json<BuildRequest>,
) -> Result<Json<BuildResponse>, (StatusCode, Json<BuildErrorResponse>)> {
    let reject = |status: StatusCode, error: String| {
        (
            status,
            Json(BuildErrorResponse {
                error,
                log: Vec::new(),
            }),
        )
    };
    validate_image_name(&name).map_err(|e| reject(StatusCode::BAD_REQUEST, e))?;
    request
        .validate()
        .map_err(|e| reject(StatusCode::BAD_REQUEST, e))?;

    let progress = BuildProgress::new();
    {
        let mut builds = state.builds.lock().unwrap_or_else(|e| e.into_inner());
        if builds.get(&name).is_some_and(|b| b.is_running()) {
            return Err(reject(
                StatusCode::CONFLICT,
                format!("a build for '{name}' is already running"),
            ));
        }
        builds.insert(name.clone(), progress.clone());
    }
    let _finish = FinishOnDrop(progress.clone());

    let registry = std::env::var("AMOEBA_REGISTRY").ok();
    let apple = crate::config::watcher::catalog_uses_apple_container(&state.catalog.load());
    let result = build_image(&name, &request, registry.as_deref(), apple, &progress).await;
    progress.finish(match &result {
        Ok(_) => BuildState::Succeeded,
        Err(_) if progress.is_cancelled() => BuildState::Cancelled,
        Err(_) => BuildState::Failed,
    });
    match result {
        Ok(outcome) => Ok(Json(BuildResponse {
            image: outcome.image,
            log: outcome.log,
        })),
        Err(failure) => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(BuildErrorResponse {
                error: failure.message,
                log: failure.log,
            }),
        )),
    }
}

/// Log lines returned by [`build_status`]; the console shows the tail.
const STATUS_LOG_LINES: usize = 200;

/// The latest build for `name`: running or finished, elapsed time, the
/// command running and the newest log lines. 404 when there has been none
/// since the gateway started.
pub async fn build_status(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<Json<BuildStatus>, (StatusCode, String)> {
    let builds = state.builds.lock().unwrap_or_else(|e| e.into_inner());
    builds
        .get(&name)
        .map(|b| Json(b.status(STATUS_LOG_LINES)))
        .ok_or((StatusCode::NOT_FOUND, format!("no build for '{name}'")))
}

/// Cancels the running build for `name`; its command is killed and the
/// build request answers 422 "cancelled". 404 when none is running.
pub async fn cancel_build(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let builds = state.builds.lock().unwrap_or_else(|e| e.into_inner());
    match builds.get(&name) {
        Some(build) if build.is_running() => {
            build.cancel();
            Ok(StatusCode::ACCEPTED)
        }
        _ => Err((
            StatusCode::NOT_FOUND,
            format!("no running build for '{name}'"),
        )),
    }
}

/// One `files` folder of an app, with what it holds.
#[derive(Serialize)]
pub struct FilesFolder {
    /// The folder's name in these routes ([`crate::config::schema::FileMount::id`]).
    pub id: String,
    /// Where the container sees it, read-only.
    pub mount: String,
    pub description: String,
    pub max_bytes: u64,
    pub used_bytes: u64,
    pub files: Vec<crate::apps::files::FileEntry>,
}

/// `GET /admin/apps/<name>/files`: each declared folder and its files.
// @lat: [[deploy#App files#Admin API]]
pub async fn list_app_files(
    State(state): State<Arc<AppState>>,
    Path(app_name): Path<String>,
) -> Result<Json<Vec<FilesFolder>>, (StatusCode, String)> {
    let folders = app_manager(&state)
        .list_files(&app_name)
        .map_err(map_manager_error)?;
    Ok(Json(
        folders
            .into_iter()
            .map(|(mount, files)| FilesFolder {
                id: mount.id(),
                max_bytes: crate::apps::files::limit(&mount),
                used_bytes: files.iter().map(|f| f.size).sum(),
                mount: mount.mount,
                description: mount.description,
                files,
            })
            .collect(),
    ))
}

/// `GET /admin/apps/<name>/files/<folder>/<path>`: the file's bytes, with
/// its SHA-256 in `x-amoeba-sha256`.
pub async fn get_app_file(
    State(state): State<Arc<AppState>>,
    Path((app_name, folder, path)): Path<(String, String, String)>,
) -> Result<axum::response::Response, (StatusCode, String)> {
    let bytes = app_manager(&state)
        .read_file(&app_name, &folder, &path)
        .map_err(map_manager_error)?;
    let content_type = if std::str::from_utf8(&bytes).is_ok() {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    };
    axum::response::Response::builder()
        .header(axum::http::header::CONTENT_TYPE, content_type)
        .header("x-amoeba-sha256", crate::apps::files::sha256(&bytes))
        .body(axum::body::Body::from(bytes))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// `PUT /admin/apps/<name>/files/<folder>/<path>`: writes the request body
/// as the file. The app sees it at once; the change is recorded.
pub async fn put_app_file(
    State(state): State<Arc<AppState>>,
    claims: axum::extract::Extension<crate::auth::Claims>,
    Path((app_name, folder, path)): Path<(String, String, String)>,
    body: Bytes,
) -> Result<Json<crate::apps::files::FileEntry>, (StatusCode, String)> {
    let entry = app_manager(&state)
        .put_file(&app_name, &folder, &path, &body, &claims.sub)
        .await
        .map_err(map_manager_error)?;
    Ok(Json(entry))
}

/// `DELETE /admin/apps/<name>/files/<folder>/<path>`.
pub async fn delete_app_file(
    State(state): State<Arc<AppState>>,
    claims: axum::extract::Extension<crate::auth::Claims>,
    Path((app_name, folder, path)): Path<(String, String, String)>,
) -> Result<StatusCode, (StatusCode, String)> {
    app_manager(&state)
        .delete_file(&app_name, &folder, &path, &claims.sub)
        .await
        .map_err(map_manager_error)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /admin/apps/<name>/file-history`: who changed which file, and the
/// hashes before and after, oldest first.
pub async fn app_file_history(
    State(state): State<Arc<AppState>>,
    Path(app_name): Path<String>,
) -> Result<Json<Vec<crate::apps::files::AuditRecord>>, (StatusCode, String)> {
    app_manager(&state)
        .file_history(&app_name)
        .map(Json)
        .map_err(map_manager_error)
}

pub(crate) fn app_manager(state: &AppState) -> AppManager {
    AppManager::new(&state.catalog_path)
}

pub(crate) fn map_manager_error(e: AppManagerError) -> (StatusCode, String) {
    match e {
        AppManagerError::Validation(msg) => (StatusCode::BAD_REQUEST, msg),
        AppManagerError::Quota(msg) | AppManagerError::Conflict(msg) => (StatusCode::CONFLICT, msg),
        AppManagerError::Forbidden(msg) => (StatusCode::FORBIDDEN, msg),
        AppManagerError::NotFound(msg) => (StatusCode::NOT_FOUND, msg),
        AppManagerError::Zip(_) | AppManagerError::Yaml(_) | AppManagerError::Json(_) => {
            (StatusCode::BAD_REQUEST, e.to_string())
        }
        AppManagerError::Io(msg) if msg.to_string().contains("not found") => {
            (StatusCode::NOT_FOUND, msg.to_string())
        }
        _ => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Applies the catalog the manager just wrote. The write already succeeded,
/// so a failed re-read is logged rather than failing the request; the file
/// watcher will still pick the change up.
fn reload_catalog(state: &AppState) {
    if let Err(e) = state.reload_catalog() {
        tracing::warn!("catalog written but not reloaded: {e}");
    }
}
