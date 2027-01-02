//! App package installation and removal.
//!
//! The manager materializes an Amoeba App Package onto disk and updates the
//! service catalog (`services.json`). Amoeba's file watcher then hot-reloads
//! the new catalog without a process restart.

use super::files::{self, AuditRecord, FileEntry, FilesError};
use super::schema::{
    AppFiles, AppManifest, AppSpec, InstallValues, PolicyGrant, PolicyPatch, ResourceSpec,
    SecretInject, expand_command,
};
use super::state::LifecycleStatus;
use crate::config::schema::{
    AppOverrides, AppSource, ContainerResources, ContainerSpec, FileMount, MachineConfig,
    Placement, ResourceQuantities, ServiceCatalog, ServiceConfig, StackSpec, UpstreamAuth,
};
use crate::lifecycle::container::readiness_budget;
use crate::lifecycle::driver::wait_until_ready;
use crate::lifecycle::names::{self, Reserved};
use crate::lifecycle::sandbox::Named;
use crate::state::AppState;
use serde_json;
use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::{info, warn};
use zip::ZipArchive;

const MANIFEST_NAME: &str = "amoeba.yaml";

#[derive(Debug)]
pub enum AppManagerError {
    Io(std::io::Error),
    Yaml(serde_yaml::Error),
    Json(serde_json::Error),
    Zip(zip::result::ZipError),
    Validation(String),
    Command(String),
    Decrypt(String),
    Quota(String),
    /// The name is taken by another service and `replace` was not set.
    Conflict(String),
    /// The caller may not touch this app.
    Forbidden(String),
    /// No such app, app folder or file.
    NotFound(String),
}

impl std::fmt::Display for AppManagerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppManagerError::Io(e) => write!(f, "io error: {e}"),
            AppManagerError::Yaml(e) => write!(f, "yaml error: {e}"),
            AppManagerError::Json(e) => write!(f, "json error: {e}"),
            AppManagerError::Zip(e) => write!(f, "zip error: {e}"),
            AppManagerError::Validation(msg) => write!(f, "validation error: {msg}"),
            AppManagerError::Command(msg) => write!(f, "command error: {msg}"),
            AppManagerError::Conflict(msg) => write!(f, "{msg}"),
            AppManagerError::Decrypt(msg) => write!(f, "decryption error: {msg}"),
            AppManagerError::Quota(msg) => write!(f, "quota exceeded: {msg}"),
            AppManagerError::Forbidden(msg) => write!(f, "{msg}"),
            AppManagerError::NotFound(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for AppManagerError {}

impl From<std::io::Error> for AppManagerError {
    fn from(e: std::io::Error) -> Self {
        AppManagerError::Io(e)
    }
}

impl From<serde_yaml::Error> for AppManagerError {
    fn from(e: serde_yaml::Error) -> Self {
        AppManagerError::Yaml(e)
    }
}

impl From<serde_json::Error> for AppManagerError {
    fn from(e: serde_json::Error) -> Self {
        AppManagerError::Json(e)
    }
}

impl From<zip::result::ZipError> for AppManagerError {
    fn from(e: zip::result::ZipError) -> Self {
        AppManagerError::Zip(e)
    }
}

/// Coordinates app installs/uninstalls. Holds the path to Amoeba's service
/// catalog, an optional age identity for decrypting secret files, and a mutex
/// so concurrent catalog writes do not corrupt the file.
pub struct AppManager {
    catalog_path: PathBuf,
    age_identity: Option<age::x25519::Identity>,
}

/// Serializes catalog writes across the whole process. Each request builds
/// its own `AppManager`, so a per-instance lock would not stop two of them
/// (an install and a settings change, say) from overwriting each other.
fn catalog_lock() -> &'static Mutex<()> {
    static LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

impl AppManager {
    pub fn new(catalog_path: impl AsRef<Path>) -> Self {
        Self::with_identity(catalog_path, age_identity_from_env())
    }

    pub fn with_identity(
        catalog_path: impl AsRef<Path>,
        identity: Option<age::x25519::Identity>,
    ) -> Self {
        Self {
            catalog_path: catalog_path.as_ref().to_path_buf(),
            age_identity: identity,
        }
    }

    fn config_dir(&self) -> PathBuf {
        self.catalog_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn stacks_dir(&self) -> PathBuf {
        self.config_dir().join("stacks")
    }

    fn secrets_dir(&self) -> PathBuf {
        self.config_dir().join("secrets")
    }

    fn files_root(&self) -> PathBuf {
        files::files_root(&self.config_dir())
    }

    /// An app's writable data folders: `data/<app>` and `cache/<app>`.
    fn data_dirs(&self, app: &str) -> [PathBuf; 2] {
        let dir = self.config_dir();
        [dir.join("data").join(app), dir.join("cache").join(app)]
    }

    /// Installs or updates an app from a `.zip` package and user-supplied
    /// values. The catalog update is serialized with the internal mutex.
    pub async fn install(
        &self,
        package_zip: &[u8],
        values: InstallValues,
    ) -> Result<AppManifest, AppManagerError> {
        if names::docker_is_off() {
            return Err(AppManagerError::Conflict(names::DOCKER_IS_OFF.into()));
        }
        let temp_dir = tempfile::tempdir()?;
        extract_zip(package_zip, temp_dir.path())?;

        let manifest_path = temp_dir.path().join(MANIFEST_NAME);
        if !manifest_path.exists() {
            return Err(AppManagerError::Validation(format!(
                "package is missing {MANIFEST_NAME}"
            )));
        }

        let manifest: AppManifest = serde_yaml::from_reader(fs::File::open(&manifest_path)?)?;
        validate_manifest(&manifest)?;

        let mut values = values;
        decrypt_secret_files(
            &manifest,
            temp_dir.path(),
            self.age_identity.as_ref(),
            &mut values,
        )
        .await?;
        validate_values(&manifest, &values)?;

        let app_name = manifest.service_name().to_string();
        let source = AppSource {
            version: (!manifest.version.is_empty()).then(|| manifest.version.clone()),
            ..values.source.clone().unwrap_or(AppSource {
                kind: "package".into(),
                id: None,
                version: None,
            })
        };
        // Checked again under the lock; this early check keeps a refused
        // install from overwriting the existing service's secrets.
        let current = load_catalog(&self.catalog_path)?;
        check_name_free(&app_name, current.services.get(&app_name), values.replace)?;
        // A container someone made by hand with this name would be replaced
        // when the app starts; refuse instead.
        // Without Docker the app cannot start, and every start looks again.
        if matches!(manifest.app, AppSpec::Image { .. })
            && let Ok(Named::Other(why)) = find_container(&app_name).await
        {
            return Err(AppManagerError::Conflict(why));
        }
        check_owner(&app_name, current.services.get(&app_name), &values)?;
        if let Some(sandbox) = &manifest.sandbox {
            check_app_networks(&app_name, &sandbox.networks, &current).await?;
        }
        let gateway = match manifest.is_compose() {
            true => crate::lifecycle::sandbox::gateway_names().await,
            false => Default::default(),
        };
        if manifest.is_compose()
            && let Some(refusal) = crate::lifecycle::sandbox::reserved_stack_name(
                &app_name,
                gateway.project.as_deref(),
            )
        {
            return Err(AppManagerError::Validation(refusal));
        }
        refuse_compose_on_apple_container(
            &manifest,
            &build_service_config(&manifest, &values, &self.stacks_dir()),
            &current,
        )?;
        let stack_dir = self.stacks_dir().join(&app_name);
        let app_secrets_dir = self.secrets_dir().join(&app_name);
        // Read and checked before anything is written.
        let seeds = read_seeds(&manifest.files, temp_dir.path())?;

        // Materialize compose file and .env for compose apps. Only these two
        // files exist beside each other: a `.env` or override file in the
        // package is never copied.
        if let AppSpec::Compose {
            compose_file,
            primary_service,
        } = &manifest.app
        {
            let src = temp_dir.path().join(compose_file);
            if !src.exists() {
                return Err(AppManagerError::Validation(format!(
                    "compose_file '{compose_file}' not found in package"
                )));
            }
            let mut compose =
                crate::lifecycle::sandbox::check_compose(&fs::read_to_string(&src)?, &app_name)
                    .map_err(AppManagerError::Validation)?;
            Reserved::new(gateway.container)
                .check_compose(&compose)
                .map_err(AppManagerError::Validation)?;
            self.check_stack_names(&app_name, &compose, &current)?;
            let env = resolved_env(&manifest, &values);
            check_dotenv(&env)?;
            // Sandboxed apps share a network with the gateway only. Without a
            // gateway container to attach, the stack stays on the shared one.
            if crate::lifecycle::sandbox::gateway_container().is_some() {
                crate::lifecycle::sandbox::isolate_compose_network(
                    &mut compose,
                    &crate::lifecycle::sandbox::network_name(&app_name),
                    primary_service.as_deref().unwrap_or(&app_name),
                    manifest.sandbox.as_ref().is_some_and(|s| s.egress),
                );
            }
            fs::create_dir_all(&stack_dir)?;
            fs::write(
                stack_dir.join("compose.yaml"),
                crate::lifecycle::sandbox::compose_text(&compose),
            )?;

            let dotenv = stack_dir.join(".env");
            if !env.is_empty() {
                let text = env
                    .iter()
                    .map(|(k, v)| format!("{k}={v}\n"))
                    .collect::<String>();
                fs::write(dotenv, text)?;
            } else if dotenv.exists() {
                // Compose would still read the previous version's.
                fs::remove_file(dotenv)?;
            }
        }

        // Kept aside until the install has passed every check, so a refused
        // one leaves the running app its keys.
        let staged_secrets = self.stage_secrets(&app_name, &values.secrets)?;

        // Update catalog under the mutex.
        let _guard = catalog_lock().lock().await;
        let mut catalog = load_catalog(&self.catalog_path)?;
        upsert_machine(&mut catalog);
        let existing = catalog.services.get(&app_name);
        check_name_free(&app_name, existing, values.replace)?;
        check_owner(&app_name, existing, &values)?;
        // An upgrade of the same app keeps its owner, so a deployer still
        // manages an app an admin upgraded; another app gets the installer.
        let deployed_by = existing
            .filter(|e| e.source.as_ref().is_some_and(|s| s.same_app(&source)))
            .and_then(|e| e.deployed_by.clone())
            .or_else(|| values.deployed_by.clone());
        // An upgrade of the same app keeps the files an admin may have
        // changed; another app taking the name starts from its own seeds.
        let keep_files =
            existing.is_some_and(|e| e.source.as_ref().is_some_and(|s| s.same_app(&source)));
        // An upgrade of the same app keeps the site's settings; another app
        // taking the name starts from its own manifest.
        let mut overrides = existing
            .filter(|e| e.source.as_ref().is_some_and(|s| s.same_app(&source)))
            .and_then(|e| e.overrides.clone())
            .unwrap_or_default();
        if let Some(newer) = values.overrides.clone() {
            if !newer.catalog_rules.is_empty() {
                return Err(AppManagerError::Validation(
                    "Save catalog rules through the access catalog endpoint".into(),
                ));
            }
            overrides.merge(newer);
        }
        let mut service_config = build_service_config(&manifest, &values, &self.stacks_dir());
        overrides
            .apply(&mut service_config)
            .map_err(AppManagerError::Validation)?;
        service_config.overrides = (!overrides.is_empty()).then_some(overrides);
        service_config.source = Some(source);
        service_config.deployed_by = deployed_by;
        // Apple containers get a fresh IP on every start, resolved by the
        // driver, so their services must not name a host.
        if crate::config::watcher::service_uses_apple_container(&service_config, &catalog) {
            service_config.placement.ip = None;
        }
        crate::config::watcher::validate_service_access(&app_name, &service_config)
            .map_err(AppManagerError::Validation)?;
        enforce_tenant_quota(&catalog, &app_name, &service_config)?;
        catalog.services.insert(app_name.clone(), service_config);
        // Refuse to write a catalog the loader would reject: the gateway would
        // keep serving the old one and the app would never appear.
        crate::config::watcher::validate_catalog(&catalog).map_err(AppManagerError::Validation)?;
        self.materialize_files(&app_name, &seeds, keep_files)?;
        replace_secrets(staged_secrets, &app_secrets_dir, || {
            save_catalog(&self.catalog_path, &catalog)
        })?;

        info!(app = %app_name, "installed/updated Amoeba app package");
        Ok(manifest)
    }

    /// Writes the secrets of an install to a new folder next to the apps'
    /// own. It is removed when dropped, unless [`replace_secrets`] moves it.
    fn stage_secrets(
        &self,
        app_name: &str,
        secrets: &HashMap<String, String>,
    ) -> Result<tempfile::TempDir, AppManagerError> {
        let root = self.secrets_dir();
        fs::create_dir_all(&root)?;
        // A leading dot: never an app's name.
        let staged = tempfile::Builder::new().prefix(".new-").tempdir_in(&root)?;
        for (key, value) in secrets {
            use std::io::Write;
            let stored = crate::sealed::seal(&format!("{app_name}/{key}"), value);
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            options
                .open(staged.path().join(key))?
                .write_all(stored.as_bytes())?;
        }
        Ok(staged)
    }

    /// Refuses a stack whose volumes or networks Docker would name like those
    /// of another installed app, which would then share them.
    fn check_stack_names(
        &self,
        app_name: &str,
        compose: &serde_json::Value,
        catalog: &ServiceCatalog,
    ) -> Result<(), AppManagerError> {
        use crate::lifecycle::sandbox::{network_name, stack_resource_names};
        let ours = stack_resource_names(compose, app_name);
        for other in catalog.services.keys().filter(|n| *n != app_name) {
            let mut theirs = fs::read_to_string(self.stacks_dir().join(other).join("compose.yaml"))
                .ok()
                .and_then(|text| serde_yaml::from_str::<serde_json::Value>(&text).ok())
                .map(|doc| stack_resource_names(&doc, other))
                .unwrap_or_default();
            theirs.insert(format!("network {}", network_name(other)));
            if let Some(shared) = ours.intersection(&theirs).next() {
                return Err(AppManagerError::Validation(format!(
                    "compose {shared} already belongs to another app; rename it, or this app"
                )));
            }
        }
        Ok(())
    }

    /// Removes an app from the catalog and cleans up its stack/secrets. Also
    /// attempts to stop any running containers.
    pub async fn uninstall(&self, app_name: &str) -> Result<(), AppManagerError> {
        let _guard = catalog_lock().lock().await;

        let mut catalog = load_catalog(&self.catalog_path)?;
        // Decided before removal: an app's machine comes from the catalog.
        let apple = catalog.services.get(app_name).is_some_and(|service| {
            crate::config::watcher::service_uses_apple_container(service, &catalog)
        });
        let service = catalog.services.remove(app_name).ok_or_else(|| {
            AppManagerError::Validation(format!("app '{app_name}' is not installed"))
        })?;
        if service.external.is_none() && names::docker_is_off() {
            return Err(AppManagerError::Conflict(names::DOCKER_IS_OFF.into()));
        }
        save_catalog(&self.catalog_path, &catalog)?;

        // Best-effort container teardown outside the critical section is fine
        // because the catalog entry is already gone; routing stops immediately.
        stop_service_containers(app_name, &service, apple).await?;

        let stack_dir = self.stacks_dir().join(app_name);
        let app_secrets_dir = self.secrets_dir().join(app_name);

        if stack_dir.exists()
            && let Err(e) = fs::remove_dir_all(&stack_dir)
        {
            warn!(app = %app_name, "failed to remove stack dir: {e}");
        }
        if app_secrets_dir.exists()
            && let Err(e) = fs::remove_dir_all(&app_secrets_dir)
        {
            warn!(app = %app_name, "failed to remove secrets dir: {e}");
        }
        let app_files_dir = self.files_root().join(app_name);
        for dir in [app_files_dir]
            .into_iter()
            .chain(self.data_dirs(app_name))
            .filter(|d| d.exists())
        {
            if let Err(e) = fs::remove_dir_all(&dir) {
                warn!(app = %app_name, "failed to remove {}: {e}", dir.display());
            }
        }

        info!(app = %app_name, "uninstalled Amoeba app package");
        Ok(())
    }

    /// Creates each declared folder that does not exist yet and copies its
    /// seed in. Without `keep`, the app's old folders are removed first.
    fn materialize_files(
        &self,
        app: &str,
        seeds: &[Seed],
        keep: bool,
    ) -> Result<(), AppManagerError> {
        let root = self.files_root();
        let app_dir = root.join(app);
        if !keep {
            // Another app taking the name starts without the old one's files
            // and data.
            for dir in [app_dir.clone()]
                .into_iter()
                .chain(self.data_dirs(app))
                .filter(|d| d.exists())
            {
                fs::remove_dir_all(&dir)?;
            }
        }
        for (mount, seed) in seeds {
            let dir = files::mount_dir(&root, app, mount);
            if dir.exists() {
                continue;
            }
            files::ensure_dir(&root, &dir)?;
            for (path, bytes) in seed {
                let (_, after) =
                    files::write(&root, &dir, path, bytes, u64::MAX).map_err(files_error)?;
                files::append_audit(
                    &self.config_dir(),
                    &AuditRecord {
                        at: files::now(),
                        actor: "install".into(),
                        app: app.into(),
                        mount: mount.id(),
                        path: path.clone(),
                        action: "seed".into(),
                        before: None,
                        after: Some(after),
                    },
                )?;
            }
        }
        Ok(())
    }

    /// Like [`Self::get_service`], but a missing app is `NotFound`.
    fn installed(&self, app: &str) -> Result<ServiceConfig, AppManagerError> {
        let catalog = load_catalog(&self.catalog_path)?;
        catalog
            .services
            .get(app)
            .cloned()
            .ok_or_else(|| AppManagerError::NotFound(format!("app '{app}' is not installed")))
    }

    /// An installed app's declared folder, by its id ([`FileMount::id`]).
    fn file_mount(&self, app: &str, id: &str) -> Result<FileMount, AppManagerError> {
        let service = self.installed(app)?;
        service
            .files
            .into_iter()
            .find(|m| m.id() == id)
            .ok_or_else(|| {
                AppManagerError::NotFound(format!("app '{app}' has no files folder '{id}'"))
            })
    }

    /// Each declared folder with its files.
    pub fn list_files(
        &self,
        app: &str,
    ) -> Result<Vec<(FileMount, Vec<FileEntry>)>, AppManagerError> {
        let service = self.installed(app)?;
        let root = self.files_root();
        service
            .files
            .into_iter()
            .map(|mount| {
                let entries = files::list(&files::mount_dir(&root, app, &mount))?;
                Ok((mount, entries))
            })
            .collect()
    }

    pub fn read_file(&self, app: &str, id: &str, path: &str) -> Result<Vec<u8>, AppManagerError> {
        let mount = self.file_mount(app, id)?;
        files::read(&files::mount_dir(&self.files_root(), app, &mount), path).map_err(files_error)
    }

    /// Writes one file and records who changed it. The running app sees the
    /// new file at once; nothing is restarted.
    pub async fn put_file(
        &self,
        app: &str,
        id: &str,
        path: &str,
        bytes: &[u8],
        actor: &str,
    ) -> Result<FileEntry, AppManagerError> {
        let _guard = catalog_lock().lock().await;
        let mount = self.file_mount(app, id)?;
        let root = self.files_root();
        let dir = files::mount_dir(&root, app, &mount);
        let (before, after) =
            files::write(&root, &dir, path, bytes, files::limit(&mount)).map_err(files_error)?;
        let path = files::validate_path(path)
            .map_err(AppManagerError::Validation)?
            .join("/");
        files::append_audit(
            &self.config_dir(),
            &AuditRecord {
                at: files::now(),
                actor: actor.into(),
                app: app.into(),
                mount: id.into(),
                path: path.clone(),
                action: "put".into(),
                before,
                after: Some(after.clone()),
            },
        )?;
        info!(app = %app, mount = %id, path = %path, actor = %actor, "app file written");
        Ok(FileEntry {
            path,
            size: bytes.len() as u64,
            sha256: after,
        })
    }

    pub async fn delete_file(
        &self,
        app: &str,
        id: &str,
        path: &str,
        actor: &str,
    ) -> Result<(), AppManagerError> {
        let _guard = catalog_lock().lock().await;
        let mount = self.file_mount(app, id)?;
        let dir = files::mount_dir(&self.files_root(), app, &mount);
        let before = files::delete(&dir, path).map_err(files_error)?;
        files::append_audit(
            &self.config_dir(),
            &AuditRecord {
                at: files::now(),
                actor: actor.into(),
                app: app.into(),
                mount: id.into(),
                path: path.trim_matches('/').into(),
                action: "delete".into(),
                before: Some(before),
                after: None,
            },
        )?;
        info!(app = %app, mount = %id, path = %path, actor = %actor, "app file deleted");
        Ok(())
    }

    /// The last 500 changes to an app's files, oldest first.
    pub fn file_history(&self, app: &str) -> Result<Vec<AuditRecord>, AppManagerError> {
        Ok(files::read_audit(&self.config_dir(), app, 500)?)
    }

    /// Lists installed app names from the catalog (best-effort, read-only).
    /// Installed app names, sorted. The catalog is a map, so without sorting
    /// the order would change on every load and the console rows would jump.
    pub fn list_installed(&self) -> Result<Vec<String>, AppManagerError> {
        let catalog = load_catalog(&self.catalog_path)?;
        let mut names: Vec<String> = catalog.services.keys().cloned().collect();
        names.sort();
        Ok(names)
    }

    /// Reads one service from the catalog on disk.
    pub fn get_service(&self, app_name: &str) -> Result<ServiceConfig, AppManagerError> {
        let catalog = load_catalog(&self.catalog_path)?;
        catalog.services.get(app_name).cloned().ok_or_else(|| {
            AppManagerError::Validation(format!("app '{app_name}' is not installed"))
        })
    }

    /// Registers a proxy-only service without allocating a workload.
    pub async fn register_external(
        &self,
        name: &str,
        service: ServiceConfig,
        secrets: HashMap<String, String>,
    ) -> Result<(), AppManagerError> {
        use crate::net::url_guard::{Limits, check_url, resolve_public};
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return Err(AppManagerError::Validation(
                "Invalid external service name".into(),
            ));
        }
        let external = service
            .external
            .as_ref()
            .ok_or_else(|| AppManagerError::Validation("Missing external upstream".into()))?;
        crate::config::watcher::validate_service_access(name, &service)
            .map_err(AppManagerError::Validation)?;
        if secrets.iter().any(|(key, value)| {
            !external
                .credentials
                .iter()
                .any(|entry| &entry.secret == key)
                || value.is_empty()
                || value.len() > 8192
                || value.bytes().any(|byte| !byte.is_ascii_graphic())
        }) {
            return Err(AppManagerError::Validation(
                "Invalid external secret values or references".into(),
            ));
        }
        let url = check_url(&external.url, &Limits::default())
            .map_err(|error| AppManagerError::Validation(error.to_string()))?;
        resolve_public(&url)
            .await
            .map_err(|error| AppManagerError::Validation(error.to_string()))?;
        let _guard = catalog_lock().lock().await;
        let mut catalog = load_catalog(&self.catalog_path)?;
        check_name_free(name, catalog.services.get(name), false)?;
        enforce_tenant_quota(&catalog, name, &service)?;
        catalog.services.insert(name.to_string(), service);
        crate::config::watcher::validate_catalog(&catalog).map_err(AppManagerError::Validation)?;
        if secrets.is_empty() {
            return save_catalog(&self.catalog_path, &catalog);
        }
        let parent = self.secrets_dir();
        fs::create_dir_all(&parent)?;
        if fs::symlink_metadata(&parent)?.file_type().is_symlink() {
            return Err(AppManagerError::Validation(
                "External secret directory must not be a symlink".into(),
            ));
        }
        let directory = parent.join(name);
        let mut create_directory = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            create_directory.mode(0o700);
        }
        create_directory.create(&directory)?;
        let save = || {
            use std::io::Write;
            for (key, value) in &secrets {
                let mut options = fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                options
                    .open(directory.join(key))?
                    .write_all(crate::sealed::seal(&format!("{name}/{key}"), value).as_bytes())?;
            }
            save_catalog(&self.catalog_path, &catalog)
        };
        if let Err(error) = save() {
            for key in secrets.keys() {
                let _ = fs::remove_file(directory.join(key));
            }
            let _ = fs::remove_dir(&directory);
            return Err(error);
        }
        Ok(())
    }

    /// Saves a new value over a secret that exists. The old value is refused:
    /// pasting it again would look like a renewal.
    pub async fn renew_secret(
        &self,
        app: &str,
        key: &str,
        value: &str,
    ) -> Result<(), AppManagerError> {
        // Shared with installs, which write the same files.
        let _guard = catalog_lock().lock().await;
        let name = format!("{app}/{key}");
        if !is_safe_secret_key(app) || !is_safe_secret_key(key) {
            return Err(AppManagerError::NotFound(format!("no saved key '{name}'")));
        }
        let path = self.secrets_dir().join(app).join(key);
        let stored = match fs::read_to_string(&path) {
            Ok(stored) => stored,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(AppManagerError::NotFound(format!("no saved key '{name}'")));
            }
            Err(e) => return Err(e.into()),
        };
        if crate::sealed::open(&name, &stored).is_ok_and(|old| old.trim_end() == value) {
            return Err(AppManagerError::Validation(
                "this is the key that is saved already; make a new one at the vendor first".into(),
            ));
        }
        let tmp = path.with_file_name(format!(".{key}.new"));
        crate::auth::users::write_private(&tmp, &crate::sealed::seal(&name, value))?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Updates access policy and writes the catalog so the watcher hot-reloads it.
    pub async fn update_policy(
        &self,
        app_name: &str,
        patch: PolicyPatch,
    ) -> Result<ServiceConfig, AppManagerError> {
        let _guard = catalog_lock().lock().await;
        let mut catalog = load_catalog(&self.catalog_path)?;
        let service = catalog.services.get_mut(app_name).ok_or_else(|| {
            AppManagerError::Validation(format!("app '{app_name}' is not installed"))
        })?;
        apply_policy_patch(service, &patch)?;
        // Record the result as a setting, so reinstalling the app keeps it.
        let touched_permissions =
            patch.permissions.is_some() || patch.grant.is_some() || patch.revoke.is_some();
        if (touched_permissions || patch.public.is_some()) && service.tenant_permissions.is_none() {
            let mut recorded = service.overrides.take().unwrap_or_default();
            recorded.merge(AppOverrides {
                permissions: touched_permissions.then(|| service.permissions.clone()),
                public: patch.public,
                ..Default::default()
            });
            service.overrides = Some(recorded);
        }
        let updated = service.clone();
        crate::config::watcher::validate_service_access(app_name, &updated)
            .map_err(AppManagerError::Validation)?;
        enforce_tenant_quota(&catalog, app_name, &updated)?;
        save_catalog(&self.catalog_path, &catalog)?;
        Ok(updated)
    }

    /// Records an MCP app's approved and changed tools.
    pub async fn set_tool_pins(
        &self,
        app_name: &str,
        pins: crate::config::schema::ToolPins,
    ) -> Result<(), AppManagerError> {
        let _guard = catalog_lock().lock().await;
        let mut catalog = load_catalog(&self.catalog_path)?;
        let service = catalog.services.get_mut(app_name).ok_or_else(|| {
            AppManagerError::Validation(format!("app '{app_name}' is not installed"))
        })?;
        service.tools = Some(pins);
        save_catalog(&self.catalog_path, &catalog)?;
        Ok(())
    }

    /// Changes an installed app's settings and keeps them for reinstalls.
    /// Returns whether its container must restart for them to apply (memory
    /// or CPU changed).
    pub async fn update_settings(
        &self,
        app_name: &str,
        settings: AppOverrides,
    ) -> Result<bool, AppManagerError> {
        if !settings.catalog_rules.is_empty() {
            return Err(AppManagerError::Validation(
                "Save catalog rules through the access catalog endpoint".into(),
            ));
        }
        let _guard = catalog_lock().lock().await;
        let mut catalog = load_catalog(&self.catalog_path)?;
        let service = catalog.services.get_mut(app_name).ok_or_else(|| {
            AppManagerError::Validation(format!("app '{app_name}' is not installed"))
        })?;
        if settings.permissions.is_some() && service.tenant_permissions.is_some() {
            return Err(AppManagerError::Validation(
                "this app uses per-org permissions; change them with PATCH /admin/apps/<name>"
                    .into(),
            ));
        }
        let limits_before = AppOverrides::current(service);
        settings
            .apply(service)
            .map_err(AppManagerError::Validation)?;
        let limits_after = AppOverrides::current(service);
        let restart = (limits_before.memory, limits_before.cpu_cores)
            != (limits_after.memory, limits_after.cpu_cores);

        let mut stored = service.overrides.take().unwrap_or_default();
        stored.merge(settings);
        service.overrides = (!stored.is_empty()).then_some(stored);

        let updated = service.clone();
        crate::config::watcher::validate_service_access(app_name, &updated)
            .map_err(AppManagerError::Validation)?;
        enforce_tenant_quota(&catalog, app_name, &updated)?;
        crate::config::watcher::validate_catalog(&catalog).map_err(AppManagerError::Validation)?;
        save_catalog(&self.catalog_path, &catalog)?;
        Ok(restart)
    }

    /// Saves explicit grants and their path rules together, using the existing
    /// permissions map and checking for concurrent edits before writing.
    pub async fn update_catalog_grants(
        &self,
        app_name: &str,
        source: &crate::config::access_catalog::CatalogSource,
        grants: Vec<crate::config::access_catalog::CatalogGrant>,
    ) -> Result<(), AppManagerError> {
        use crate::config::access_catalog::{CatalogResource, add_path_rule, validate_resources};
        let _guard = catalog_lock().lock().await;
        let mut catalog = load_catalog(&self.catalog_path)?;
        let service = catalog.services.get_mut(app_name).ok_or_else(|| {
            AppManagerError::Validation(format!("app '{app_name}' is not installed"))
        })?;
        if service.catalog.as_deref() != Some(source) {
            return Err(AppManagerError::Conflict(
                "The catalog source changed; reopen settings".into(),
            ));
        }
        if service.public || service.tenant_permissions.is_some() {
            return Err(AppManagerError::Validation(
                "Catalog grants require a private service with a single permission map".into(),
            ));
        }

        let mut stored = service.overrides.take().unwrap_or_default();
        let rules = service.operation_rules.get_or_insert_with(Vec::new);
        let mut seen = std::collections::HashSet::new();
        for grant in grants {
            let op = grant.action.operation.clone();
            if !seen.insert(op.clone()) {
                return Err(AppManagerError::Validation(
                    "Edit each operation only once".into(),
                ));
            }
            let current = service
                .permissions
                .get(&op)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if current != grant.expected_roles {
                return Err(AppManagerError::Conflict(format!(
                    "Permissions for '{op}' changed; reopen settings"
                )));
            }
            if grant.roles.iter().any(|role| {
                role.trim() != role
                    || role.is_empty()
                    || role.len() > 128
                    || role.contains(',')
                    || role.chars().any(char::is_control)
            }) {
                return Err(AppManagerError::Validation(
                    "Invalid role in catalog grant".into(),
                ));
            }
            let default_op = crate::config::access_catalog::reserved_operation(&op);
            let dedicated_rule = !default_op && grant.action.matcher.is_some();
            validate_resources(
                app_name,
                &[CatalogResource {
                    id: "selected".into(),
                    label: String::new(),
                    actions: vec![grant.action.clone()],
                }],
            )
            .map_err(AppManagerError::Validation)?;
            if let Some(matcher) = grant.action.matcher.as_ref().filter(|_| !dedicated_rule) {
                return Err(AppManagerError::Validation(format!(
                    "A catalog path rule needs a dedicated operation name: '{op}' ({} {}) is reserved for method-wide access",
                    matcher.methods.join(","),
                    matcher.path
                )));
            }
            if let Some(rule) = grant.action.path_rule() {
                let before = rules.len();
                add_path_rule(rules, rule.clone()).map_err(AppManagerError::Validation)?;
                if rules.len() != before {
                    stored.catalog_rules.push(rule);
                }
            } else if !default_op && !rules.iter().any(|rule| rule.operation == op) {
                return Err(AppManagerError::Validation(format!(
                    "No rule resolves operation '{op}'"
                )));
            }
            if grant.roles.is_empty() && !op.starts_with("tool:") {
                service.permissions.remove(&op);
            } else {
                service.permissions.insert(op, grant.roles);
            }
        }
        stored.permissions = Some(service.permissions.clone());
        service.overrides = Some(stored);
        crate::config::watcher::validate_catalog(&catalog).map_err(AppManagerError::Validation)?;
        save_catalog(&self.catalog_path, &catalog)?;
        Ok(())
    }
}

/// Puts the staged secrets in the place of the app's old ones and runs
/// `save`, which writes the catalog. Every old secret goes, also those not
/// given again: the new version may be another image, and must not receive a
/// key that was entered for the old one. When `save` fails, the old ones
/// come back.
// @lat: [[secrets#Replacing an app]]
fn replace_secrets(
    staged: tempfile::TempDir,
    target: &Path,
    save: impl FnOnce() -> Result<(), AppManagerError>,
) -> Result<(), AppManagerError> {
    let root = target.parent().unwrap_or(Path::new("."));
    let old = tempfile::Builder::new().prefix(".old-").tempdir_in(root)?;
    let kept = old.path().join("secrets");
    let had_old = target.exists();
    if had_old {
        fs::rename(target, &kept)?;
    }
    let result = fs::rename(staged.path(), target)
        .map_err(AppManagerError::from)
        .and_then(|()| save());
    if result.is_err() {
        if target.exists() {
            fs::remove_dir_all(target)?;
        }
        if had_old {
            fs::rename(&kept, target)?;
        }
    }
    result
}

/// Refuses to install onto a name another service holds, unless replacing.
fn check_name_free(
    app_name: &str,
    existing: Option<&ServiceConfig>,
    replace: bool,
) -> Result<(), AppManagerError> {
    match existing {
        Some(service) if !replace => {
            let from = service
                .source
                .as_ref()
                .map(|s| format!(", installed from {}", s.describe()))
                .unwrap_or_default();
            Err(AppManagerError::Conflict(format!(
                "a service named '{app_name}' already exists{from}. Choose another name, or install with replace: true to replace it"
            )))
        }
        _ => Ok(()),
    }
}

/// A caller with only the `deployer` role may replace only an app it
/// deployed itself.
fn check_owner(
    app_name: &str,
    existing: Option<&ServiceConfig>,
    values: &InstallValues,
) -> Result<(), AppManagerError> {
    match existing {
        Some(service)
            if values.deployer_only
                && (service.deployed_by.is_none() || service.deployed_by != values.deployed_by) =>
        {
            Err(AppManagerError::Forbidden(format!(
                "'{app_name}' was not deployed by you; a deploy token may replace only its own apps"
            )))
        }
        _ => Ok(()),
    }
}

/// A declared folder and the seed files (path, bytes) the package ships for it.
type Seed = (FileMount, Vec<(String, Vec<u8>)>);

/// Each declared folder with the seed files the package ships for it.
fn read_seeds(entries: &[AppFiles], package_dir: &Path) -> Result<Vec<Seed>, AppManagerError> {
    entries
        .iter()
        .map(|entry| {
            let mount = entry.to_mount();
            let seed = match &entry.seed {
                Some(seed) => files::seed_files(&package_dir.join(seed), files::limit(&mount))
                    .map_err(AppManagerError::Validation)?,
                None => Vec::new(),
            };
            Ok((mount, seed))
        })
        .collect()
}

/// The Docker container named after an app, or why Docker cannot say.
async fn find_container(app: &str) -> Result<Named, bollard::errors::Error> {
    let docker = bollard::Docker::connect_with_defaults()?;
    crate::lifecycle::sandbox::find_container(&docker, app).await
}

/// Refuses an install that asks for a network the app may not join.
async fn check_app_networks(
    app: &str,
    networks: &[String],
    catalog: &ServiceCatalog,
) -> Result<(), AppManagerError> {
    use crate::lifecycle::sandbox::{Moment, NetworkError, NetworkRules};
    if networks.is_empty() {
        return Ok(());
    }
    let rules = NetworkRules::new(app, catalog);
    let docker = bollard::Docker::connect_with_defaults().ok();
    let mut checked = rules
        .check(app, networks, docker.as_ref(), Moment::Install)
        .await;
    if let Err(NetworkError::Unknown(e)) = &checked {
        // Without Docker the app cannot start either, and every start checks
        // again. The names and the admin's list still count here.
        warn!(app, "cannot look up the app's networks in Docker: {e}");
        checked = rules.check(app, networks, None, Moment::Install).await;
    }
    match checked {
        Err(NetworkError::Refused(why)) => Err(AppManagerError::Validation(why)),
        _ => Ok(()),
    }
}

fn files_error(e: FilesError) -> AppManagerError {
    match e {
        FilesError::Invalid(m) | FilesError::TooLarge(m) => AppManagerError::Validation(m),
        FilesError::NotFound(p) => AppManagerError::NotFound(format!("no file '{p}'")),
        FilesError::Io(e) => AppManagerError::Io(e),
    }
}

fn extract_zip(zip_bytes: &[u8], dest: &Path) -> Result<(), AppManagerError> {
    let reader = Cursor::new(zip_bytes);
    let mut archive = ZipArchive::new(reader)?;

    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        let outpath = match file.enclosed_name() {
            Some(path) => dest.join(path),
            None => continue,
        };

        if file.is_dir() {
            fs::create_dir_all(&outpath)?;
        } else {
            if let Some(parent) = outpath.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut out = fs::File::create(&outpath)?;
            std::io::copy(&mut file, &mut out)?;
        }
    }
    Ok(())
}

pub(crate) fn validate_manifest(manifest: &AppManifest) -> Result<(), AppManagerError> {
    if manifest.api_version != "v1" {
        return Err(AppManagerError::Validation(format!(
            "unsupported api_version: {}",
            manifest.api_version
        )));
    }

    if manifest.name.is_empty() || manifest.name.contains('/') || manifest.name.contains('\\') {
        return Err(AppManagerError::Validation(
            "app name must be non-empty and not contain path separators".to_string(),
        ));
    }
    Reserved::new(None)
        .check_app(manifest.service_name())
        .map_err(AppManagerError::Validation)?;

    if let Some(catalog) = &manifest.catalog {
        catalog
            .validate(&manifest.name)
            .map_err(AppManagerError::Validation)?;
        if matches!(
            catalog.as_ref(),
            crate::config::access_catalog::CatalogSource::Mcp
        ) && !manifest
            .interface
            .as_ref()
            .is_some_and(|interface| interface.r#type == crate::config::schema::InterfaceType::Mcp)
        {
            return Err(AppManagerError::Validation(
                "MCP catalog requires an MCP interface".into(),
            ));
        }
    }
    if let Some(interface) = &manifest.interface {
        interface.validate().map_err(AppManagerError::Validation)?;
    }
    if let Some(sandbox) = &manifest.sandbox {
        sandbox.validate().map_err(AppManagerError::Validation)?;
    }
    if let Some(bad) = manifest
        .calls
        .iter()
        .find(|s| s.is_empty() || s.contains('/') || s.as_str() == manifest.name)
    {
        return Err(AppManagerError::Validation(format!(
            "calls: '{bad}' is not another service's name"
        )));
    }
    if let AppSpec::Compose { compose_file, .. } = &manifest.app {
        if !Path::new(compose_file)
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
        {
            return Err(AppManagerError::Validation(
                "compose_file must be a path inside the package, like compose.yaml".into(),
            ));
        }
        let names = manifest
            .schema
            .env
            .keys()
            .chain(manifest.schema.secrets.keys());
        if let Some(name) = names
            .into_iter()
            .find(|n| crate::lifecycle::sandbox::steers_docker_compose(n))
        {
            return Err(AppManagerError::Validation(format!(
                "schema: '{name}' is not allowed in a compose app, docker compose reads it \
                 itself; rename it (APP_{name}) and set {name}: ${{APP_{name}}} under the \
                 service's environment"
            )));
        }
    }
    if let AppSpec::Image { command, .. } = &manifest.app
        && command.iter().any(|a| a.is_empty() || a.contains('\0'))
    {
        return Err(AppManagerError::Validation(
            "app.command entries must be non-empty".into(),
        ));
    }

    if manifest.placement.port == 0 {
        return Err(AppManagerError::Validation(
            "placement.port is required".to_string(),
        ));
    }
    manifest
        .start_command()
        .map_err(AppManagerError::Validation)?;
    // Image apps get PORT = placement.port; letting the installer set it too
    // would point the app at a port the gateway does not probe.
    let port_secret = manifest
        .schema
        .secrets
        .get("PORT")
        .is_some_and(|s| s.inject == SecretInject::Env);
    if !manifest.is_compose() && (manifest.schema.env.contains_key("PORT") || port_secret) {
        return Err(AppManagerError::Validation(
            "schema must not declare PORT: it is set from placement.port".into(),
        ));
    }

    if manifest.public && (manifest.tenant.is_some() || manifest.tenant_permissions.is_some()) {
        return Err(AppManagerError::Validation(
            "a public app cannot also set tenant or tenant_permissions".into(),
        ));
    }
    if manifest.tenant.is_some() && manifest.tenant_permissions.is_some() {
        return Err(AppManagerError::Validation(
            "set tenant or tenant_permissions, not both".into(),
        ));
    }
    if manifest.tenant_permissions.is_some() && !manifest.permissions.is_empty() {
        return Err(AppManagerError::Validation(
            "tenant_permissions replaces permissions; omit permissions".into(),
        ));
    }

    for (key, field) in &manifest.schema.env {
        if !crate::apps::schema::ENV_TYPES.contains(&field.r#type.as_str()) {
            return Err(AppManagerError::Validation(format!(
                "env {key}: unknown type '{}' (use string, number, integer or boolean)",
                field.r#type
            )));
        }
        if field.options.as_ref().is_some_and(|o| o.is_empty()) {
            return Err(AppManagerError::Validation(format!(
                "env {key}: options must not be empty"
            )));
        }
        if let Some(default) = &field.default {
            field
                .check(default)
                .map_err(|e| AppManagerError::Validation(format!("env {key}: default {e}")))?;
        }
    }

    // Secret keys become file names under the secrets directory and header
    // suffixes, so they must not contain path separators or start with a dot.
    for key in manifest.schema.secrets.keys() {
        if !is_safe_secret_key(key) {
            return Err(AppManagerError::Validation(format!(
                "invalid secret name: {key:?}"
            )));
        }
    }

    if !manifest.files.is_empty() {
        if matches!(manifest.app, AppSpec::Compose { .. }) {
            return Err(AppManagerError::Validation(
                "files are supported for image apps; a compose app can declare its own volumes"
                    .into(),
            ));
        }
        files::validate_manifest_files(&manifest.files).map_err(AppManagerError::Validation)?;
    }
    if !manifest.data.is_empty() {
        if matches!(manifest.app, AppSpec::Compose { .. }) {
            return Err(AppManagerError::Validation(
                "data is supported for image apps; a compose app can declare its own volumes"
                    .into(),
            ));
        }
        let file_mounts: Vec<String> = manifest.files.iter().map(|f| f.mount.clone()).collect();
        files::validate_data(&manifest.data, &file_mounts).map_err(AppManagerError::Validation)?;
    }

    if let Some(auth) = &manifest.upstream_auth {
        if !manifest.schema.secrets.contains_key(&auth.secret) {
            return Err(AppManagerError::Validation(format!(
                "upstream_auth.secret '{}' is not declared in schema.secrets",
                auth.secret
            )));
        }
        match (auth.r#type.as_str(), &auth.header_name) {
            ("bearer_static", _) | ("custom_header", Some(_)) => {}
            ("custom_header", None) => {
                return Err(AppManagerError::Validation(
                    "upstream_auth type custom_header needs header_name".into(),
                ));
            }
            (other, _) => {
                return Err(AppManagerError::Validation(format!(
                    "unknown upstream_auth type '{other}'"
                )));
            }
        }
    }

    if let Some(resources) = &manifest.resources {
        if let Some(memory) = &resources.memory {
            crate::config::schema::parse_quantity_to_mb(memory).map_err(|e| {
                AppManagerError::Validation(format!("invalid resources.memory: {e}"))
            })?;
        }
        if let Some(gpu_vram) = &resources.gpu_vram {
            crate::config::schema::parse_quantity_to_mb(gpu_vram).map_err(|e| {
                AppManagerError::Validation(format!("invalid resources.gpu_vram: {e}"))
            })?;
        }
    }

    Ok(())
}

fn validate_values(manifest: &AppManifest, values: &InstallValues) -> Result<(), AppManagerError> {
    // Ensure required secrets are present.
    for (key, field) in &manifest.schema.secrets {
        if field.required && !values.secrets.contains_key(key) {
            return Err(AppManagerError::Validation(format!(
                "missing required secret: {key}"
            )));
        }
        if let (Some(pattern), Some(value)) = (&field.validation_pattern, values.secrets.get(key)) {
            let regex = regex_lite::Regex::new(pattern).map_err(|e| {
                AppManagerError::Validation(format!("invalid regex for {key}: {e}"))
            })?;
            if !regex.is_match(value) {
                return Err(AppManagerError::Validation(format!(
                    "secret {key} does not match required pattern"
                )));
            }
        }
    }

    // Only declared secrets are injected. An undeclared one would be written to
    // disk under a caller-chosen name and never used, so reject it.
    for key in values.secrets.keys() {
        if !manifest.schema.secrets.contains_key(key) {
            return Err(AppManagerError::Validation(format!(
                "unexpected secret value: {key}"
            )));
        }
    }

    // The gateway sends this one upstream: without a value there is nothing
    // to send, and a leftover of an earlier app must never be sent instead.
    if let Some(auth) = &manifest.upstream_auth
        && !values
            .secrets
            .get(&auth.secret)
            .is_some_and(|v| !v.is_empty())
    {
        return Err(AppManagerError::Validation(format!(
            "missing secret {}: upstream_auth sends it to the app",
            auth.secret
        )));
    }

    // Ensure provided env values correspond to declared fields.
    for key in values.env.keys() {
        if !manifest.schema.env.contains_key(key) {
            return Err(AppManagerError::Validation(format!(
                "unexpected env value: {key}"
            )));
        }
    }

    // An empty value counts as not given, so the default still applies.
    for (key, field) in &manifest.schema.env {
        match values.env.get(key).filter(|v| !v.is_empty()) {
            Some(value) => field
                .check(value)
                .map_err(|e| AppManagerError::Validation(format!("env {key} {e}")))?,
            None if field.required && field.fallback().is_none() => {
                return Err(AppManagerError::Validation(format!(
                    "missing required env value: {key}"
                )));
            }
            None => {}
        }
    }

    Ok(())
}

pub(crate) fn is_safe_secret_key(key: &str) -> bool {
    let mut chars = key.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

async fn decrypt_secret_files(
    manifest: &AppManifest,
    package_root: &Path,
    identity: Option<&age::x25519::Identity>,
    values: &mut InstallValues,
) -> Result<(), AppManagerError> {
    let identity = match identity {
        Some(id) => id,
        None => {
            // If no age identity is configured, encrypted secret files cannot be
            // decrypted. This is only an error if the package actually uses them.
            let any_encrypted = manifest.schema.secrets.values().any(|f| f.file.is_some());
            if any_encrypted {
                return Err(AppManagerError::Decrypt(
                    "package contains age-encrypted secret files but AMOEBA_AGE_SECRET_KEY is not set"
                        .to_string(),
                ));
            }
            return Ok(());
        }
    };

    for (key, field) in &manifest.schema.secrets {
        let Some(file_path) = &field.file else {
            continue;
        };

        // User-provided values take precedence over encrypted files.
        if values.secrets.contains_key(key) {
            continue;
        }

        let full_path = package_root.join(file_path);
        if !full_path.exists() {
            return Err(AppManagerError::Validation(format!(
                "secret file for '{key}' not found in package: {file_path}"
            )));
        }

        let plaintext = decrypt_age_file(&full_path, identity).await?;
        let plaintext = String::from_utf8(plaintext).map_err(|e| {
            AppManagerError::Decrypt(format!("secret '{key}' is not valid UTF-8: {e}"))
        })?;

        values.secrets.insert(key.clone(), plaintext);
    }

    Ok(())
}

fn age_identity_from_env() -> Option<age::x25519::Identity> {
    std::env::var("AMOEBA_AGE_SECRET_KEY")
        .ok()
        .and_then(|key| age::x25519::Identity::from_str(&key).ok())
}

async fn decrypt_age_file(
    path: &Path,
    identity: &age::x25519::Identity,
) -> Result<Vec<u8>, AppManagerError> {
    let file = fs::File::open(path)?;
    let decryptor = age::Decryptor::new(file)
        .map_err(|e| AppManagerError::Decrypt(format!("failed to create age decryptor: {e}")))?;

    if decryptor.is_scrypt() {
        return Err(AppManagerError::Decrypt(
            "passphrase-encrypted age files are not supported".to_string(),
        ));
    }
    let mut plaintext = Vec::new();
    let mut reader = decryptor
        .decrypt(std::iter::once(identity as &dyn age::Identity))
        .map_err(|e| AppManagerError::Decrypt(format!("failed to decrypt recipients: {e}")))?;
    reader.read_to_end(&mut plaintext)?;

    Ok(plaintext)
}

fn load_catalog(path: &Path) -> Result<ServiceCatalog, AppManagerError> {
    if !path.exists() {
        return Ok(ServiceCatalog {
            version: 1,
            machines: HashMap::new(),
            scheduling: None,
            max_services_per_tenant: None,
            services: HashMap::new(),
        });
    }
    let content = fs::read_to_string(path)?;
    let catalog: ServiceCatalog = serde_json::from_str(&content)?;
    Ok(catalog)
}

fn save_catalog(path: &Path, catalog: &ServiceCatalog) -> Result<(), AppManagerError> {
    let content = serde_json::to_string_pretty(catalog)?;
    fs::write(path, content)?;
    Ok(())
}

/// Ensures a default `local` machine exists so that single-machine apps validate.
/// A compose app on an `apple-container` machine would start under Docker
/// and route to its compose service name, which only Docker's network
/// resolves, so it would fail later as "nothing answered on port N". Refuse
/// it up front instead.
// @lat: [[dev#Native mode on macOS#Compose apps are refused]]
fn refuse_compose_on_apple_container(
    manifest: &AppManifest,
    service: &ServiceConfig,
    catalog: &ServiceCatalog,
) -> Result<(), AppManagerError> {
    if manifest.is_compose()
        && crate::config::watcher::service_uses_apple_container(service, catalog)
    {
        return Err(AppManagerError::Validation(format!(
            "'{}' is a compose app, and this gateway runs apps with Apple containers, \
             which cannot run compose apps; restart the gateway in Docker mode \
             (scripts/dev.sh --docker) or package the app as a single image",
            manifest.service_name()
        )));
    }
    Ok(())
}

fn upsert_machine(catalog: &mut ServiceCatalog) {
    if catalog.machines.is_empty() {
        catalog.machines.insert(
            "local".to_string(),
            MachineConfig {
                r#type: "vm".to_string(),
                drivers: vec!["docker".to_string()],
                resources: ResourceQuantities::default(),
            },
        );
    }
}

/// Compose expands `$NAME` in `.env` values too, so a value could read the
/// variables `docker compose` keeps from the gateway, and a line break would
/// add a line of its own, such as a `COMPOSE_*` setting.
fn check_dotenv(env: &HashMap<String, String>) -> Result<(), AppManagerError> {
    for (key, value) in env {
        if key.contains(['=', '\n', '\r']) || value.contains(['\n', '\r']) {
            return Err(AppManagerError::Validation(format!(
                "env {key:?}: line breaks are not allowed in a compose app's settings; put \
                 text of several lines in schema.secrets"
            )));
        }
        if let Some(name) = crate::lifecycle::sandbox::gateway_variable(value, false) {
            return Err(AppManagerError::Validation(format!(
                "env '{key}': ${name} is not allowed, it is a variable of the gateway; write \
                 the value itself"
            )));
        }
    }
    Ok(())
}

/// Install values with declared defaults filled in. An empty value counts as
/// not given, as in [`validate_values`].
fn resolved_env(manifest: &AppManifest, values: &InstallValues) -> HashMap<String, String> {
    manifest
        .schema
        .env
        .iter()
        .filter_map(|(key, field)| {
            let value = values
                .env
                .get(key)
                .map(String::as_str)
                .filter(|v| !v.is_empty())
                .or(field.fallback())?;
            Some((key.clone(), value.to_string()))
        })
        .collect()
}

fn build_service_config(
    manifest: &AppManifest,
    values: &InstallValues,
    stacks_root: &Path,
) -> ServiceConfig {
    let upstream_host = match &manifest.app {
        AppSpec::Image { .. } => manifest.service_name().to_string(),
        AppSpec::Compose {
            primary_service, ..
        } => primary_service
            .clone()
            .unwrap_or_else(|| manifest.service_name().to_string()),
    };

    let placement = Placement {
        r#type: "vm".to_string(),
        ip: match &manifest.app {
            AppSpec::Image { .. } => Some(manifest.service_name().to_string()),
            AppSpec::Compose { .. } => None,
        },
        primary_service: match &manifest.app {
            AppSpec::Image { .. } => None,
            AppSpec::Compose { .. } => Some(upstream_host),
        },
        port: manifest.placement.port,
        cooldown_seconds: manifest.placement.cooldown_seconds,
        startup_timeout_seconds: manifest.placement.startup_timeout_seconds,
        machine: manifest.placement.machine.clone(),
    };

    let mut env_from_secret = HashMap::new();
    let mut header_from_secret = HashMap::new();
    for (key, field) in &manifest.schema.secrets {
        // An optional secret left empty is not injected: there is no file
        // for it, and the app would fail to start looking for one.
        if !values.secrets.get(key).is_some_and(|v| !v.is_empty()) {
            continue;
        }
        let secret_ref = format!("{}/{}", manifest.service_name(), key);
        match field.inject {
            SecretInject::Env => {
                env_from_secret.insert(key.clone(), secret_ref);
            }
            SecretInject::Proxy => {
                header_from_secret.insert(key.clone(), secret_ref);
            }
        }
    }

    let container = match &manifest.app {
        AppSpec::Image { image, command } => {
            let mut env = resolved_env(manifest, values);
            env.insert("PORT".into(), manifest.placement.port.to_string());

            Some(ContainerSpec {
                image: image.clone(),
                runtime: manifest.placement.runtime.clone(),
                resources: manifest
                    .resources
                    .as_ref()
                    .map(resource_spec_to_container_resources),
                env,
                // Validated by validate_manifest.
                command: expand_command(command, manifest.placement.port).unwrap_or_default(),
            })
        }
        AppSpec::Compose { .. } => None,
    };

    let stack_spec = match &manifest.app {
        AppSpec::Compose { .. } => {
            let compose_path = stacks_root
                .join(manifest.service_name())
                .join("compose.yaml");
            Some(StackSpec {
                compose_file: Some(compose_path.to_string_lossy().to_string()),
                project_name: Some(manifest.service_name().to_string()),
                compose_version: Some("3.8".to_string()),
                env_vars: resolved_env(manifest, values),
                services: None,
                networks: HashMap::new(),
            })
        }
        AppSpec::Image { .. } => None,
    };

    ServiceConfig {
        external: None,
        placement,
        container,
        stack_spec,
        permissions: manifest.permissions.clone(),
        tenant: manifest.tenant.clone(),
        tenant_permissions: manifest.tenant_permissions.clone(),
        upstream_auth: manifest.upstream_auth.as_ref().map(|auth| UpstreamAuth {
            r#type: auth.r#type.clone(),
            token_env_var: None,
            header_name: auth.header_name.clone(),
            token_secret: Some(format!("{}/{}", manifest.service_name(), auth.secret)),
        }),
        public: manifest.public,
        catalog: manifest.catalog.clone(),
        operation_rules: (!manifest.operation_rules.is_empty())
            .then(|| manifest.operation_rules.clone()),
        env_from_secret,
        header_from_secret,
        local_upstream: manifest.local_upstream,
        interface: manifest.interface.clone(),
        calls: manifest.calls.clone(),
        sandbox: Some(manifest.sandbox.clone().unwrap_or_default()),
        rate_limit_per_minute: manifest.rate_limit_per_minute,
        tools: None,
        source: None,
        overrides: None,
        flow: Some(manifest.flow_labels()),
        deployed_by: None,
        files: manifest.files.iter().map(AppFiles::to_mount).collect(),
        data: manifest.data.clone(),
    }
}

fn resource_spec_to_container_resources(spec: &ResourceSpec) -> ContainerResources {
    ContainerResources {
        limits: ResourceQuantities {
            memory: spec.memory.as_ref().map(|m| {
                crate::config::schema::Quantity(
                    crate::config::schema::parse_quantity_to_mb(m).expect("validated earlier"),
                )
            }),
            cpu_cores: spec.cpu_cores,
            gpu_vram: spec.gpu_vram.as_ref().map(|v| {
                crate::config::schema::Quantity(
                    crate::config::schema::parse_quantity_to_mb(v).expect("validated earlier"),
                )
            }),
        },
    }
}

/// `apple`: the app's machine runs Apple containers, so its container is
/// removed with the `container` CLI and Docker is left alone.
async fn stop_service_containers(
    app_name: &str,
    service: &ServiceConfig,
    apple: bool,
) -> Result<(), AppManagerError> {
    let stack_file = service
        .stack_spec
        .as_ref()
        .and_then(|s| s.compose_file.as_deref());
    let project = match stack_file {
        Some(_) => crate::lifecycle::sandbox::gateway_names().await.project,
        None => None,
    };
    if let Some(file) = stack_file
        && crate::lifecycle::sandbox::reserved_stack_name(app_name, project.as_deref()).is_some()
    {
        // An app from before the name was refused. `docker compose -p` below
        // would remove the whole project, which is the gateway's own.
        if let Err(e) = crate::lifecycle::sandbox::on_stack_containers(
            app_name,
            Path::new(file),
            &["rm", "-f", "-v"],
        )
        .await
        {
            warn!(app = %app_name, "removing the app's containers failed: {e}");
        }
    } else if service.stack_spec.is_some() {
        // `rm -v` removes the containers with their anonymous volumes; the
        // stack's named volumes stay, as `down` without `-v` keeps them.
        for args in [
            ["compose", "-p", app_name, "rm", "--stop", "--force", "-v"].as_slice(),
            &["compose", "-p", app_name, "down"],
        ] {
            let output = Command::new("docker").args(args).output().await?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                warn!(app = %app_name, "docker {} failed: {stderr}", args.join(" "));
            }
        }
    } else if service.container.is_some() && !apple {
        match find_container(app_name).await {
            Ok(Named::App(_)) => {
                // `-v`: the image's anonymous volumes go with the container.
                let output = Command::new("docker")
                    .args(["rm", "-f", "-v", app_name])
                    .output()
                    .await?;
                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    if !stderr.contains("No such container") {
                        warn!(app = %app_name, "docker rm failed: {stderr}");
                    }
                }
            }
            Ok(Named::None) => {}
            Ok(Named::Other(why)) => warn!(app = %app_name, "{why}; not removing it"),
            Err(e) => warn!(app = %app_name, "the app's container was not removed: {e}"),
        }
    }
    // Apple containers (macOS native mode): the container and its network.
    if service.container.is_some() && apple {
        let _ = Command::new("container")
            .args(["delete", "--force", app_name])
            .output()
            .await;
        let _ = Command::new("container")
            .args([
                "network",
                "delete",
                &crate::lifecycle::sandbox::network_name(app_name),
            ])
            .output()
            .await;
    }
    // The app's own Docker network, if it had one. Best effort: absent is fine.
    if service.sandbox.is_some() && !apple {
        let network = crate::lifecycle::sandbox::network_name(app_name);
        if let Some(gateway) = crate::lifecycle::sandbox::gateway_container() {
            let _ = Command::new("docker")
                .args(["network", "disconnect", "-f", &network, &gateway])
                .output()
                .await;
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &network])
            .output()
            .await;
    }
    Ok(())
}

/// Spawn a background task that pulls an app's image(s), starts it once, and
/// probes its port. The task updates the per-app `AppLifecycleState` as it
/// progresses (`installed` -> `pulling` -> `ready`/`error`), and records each
/// step as lifecycle events under one operation ID, with `cause` (`install`,
/// `gateway_start` or `retry`).
pub fn spawn_readiness_probe(state: Arc<AppState>, app_name: String, cause: &'static str) {
    tokio::spawn(async move {
        // A lockdown stops every app at start; this probe, which the same
        // start spawns for each app, starts it only once the server unlocks.
        while state.lockdown.locked().is_some() {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let Some(app_state) = state.app_state(&app_name) else {
            return;
        };

        // If another probe already finished (e.g. catalog reload after install),
        // leave it alone.
        let snap = app_state.snapshot();
        if matches!(snap.state, LifecycleStatus::Ready | LifecycleStatus::Error) {
            return;
        }

        app_state.transition(LifecycleStatus::Pulling, None);
        let op = crate::ledger::new_operation_id();
        let ledger = state.ledger.get().cloned();
        let record = |orgs: &[&str], kind: &'static str, phase: &'static str| {
            crate::ledger::LifecycleEvent::new(&app_name, orgs, kind, phase)
                .op(&op)
                .cause(cause)
        };
        let note =
            |e: crate::ledger::LifecycleEvent| crate::ledger::note_lifecycle(ledger.as_ref(), e);

        // Wait for the catalog watcher to pick up the just-written service
        // (it reloads asynchronously after the install handler writes
        // services.json). Bound the wait so a stuck watcher does not hang
        // this probe forever; a real removal still surfaces as an error.
        let service_cfg = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(cfg) = state.catalog.load().services.get(&app_name).cloned() {
                    return Some(cfg);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or(None);

        let Some(service_cfg) = service_cfg else {
            app_state.transition(
                LifecycleStatus::Error,
                Some("service removed from catalog".to_string()),
            );
            note(record(&[], "app.prepare", "failed").reason("not_in_catalog"));
            return;
        };
        let orgs = orgs_of(&service_cfg);
        let event = |kind, phase| record(&orgs, kind, phase);

        // Before the pull: one that fails would leave the app running.
        let driver = state.drivers.load().get(&app_name).cloned();
        if let Some(driver) = driver
            && let Err(e) = driver.refuse_unsafe().await
        {
            note(event("app.start", "failed").reason("start_failed"));
            app_state.transition(
                LifecycleStatus::Error,
                Some(format!("failed to start: {e}")),
            );
            return;
        }

        let apple = crate::config::watcher::service_uses_apple_container(
            &service_cfg,
            &state.catalog.load(),
        );
        // Only an actual pull is recorded; an image already here needs none.
        let pull_began = std::sync::Mutex::new(None::<Instant>);
        let pulled = pull_images(&service_cfg, apple, || {
            *pull_began.lock().unwrap() = Some(Instant::now());
            note(event("image.pull", "requested"));
        })
        .await;
        let pull_began = *pull_began.lock().unwrap();
        if let Some(began) = pull_began {
            note(match &pulled {
                Ok(()) => event("image.pull", "completed").took(began.elapsed()),
                Err(e) => event("image.pull", "failed")
                    .reason(pull_failure_reason(e))
                    .took(began.elapsed()),
            });
        }
        if let Err(e) = pulled {
            if pull_began.is_none() {
                note(event("image.pull", "failed").reason(pull_failure_reason(&e)));
            }
            app_state.transition(
                LifecycleStatus::Error,
                Some(format!("image pull failed: {e}")),
            );
            return;
        }

        // Wait for the driver to be built by the catalog watcher (it reloads
        // after the install write). Bound the wait so a stuck watcher does not
        // hang this probe forever.
        let driver = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(d) = state.drivers.load().get(&app_name).cloned() {
                    return Some(d);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or(None);

        let Some(driver) = driver else {
            app_state.transition(
                LifecycleStatus::Error,
                Some("driver was not built in time".to_string()),
            );
            note(event("app.prepare", "failed").reason("driver_not_built"));
            return;
        };

        note(event("app.start", "requested"));
        let starting = Instant::now();
        let runtimes = state.runtime_states.load_full();
        let runtime = runtimes.get(&app_name).cloned().unwrap_or_default();
        let resolved_host = match driver.ensure_started(&runtime).await {
            Ok(host) => {
                note(event("app.start", "completed").took(starting.elapsed()));
                host
            }
            Err(e) => {
                note(
                    event("app.start", "failed")
                        .reason("start_failed")
                        .took(starting.elapsed()),
                );
                app_state.transition(
                    LifecycleStatus::Error,
                    Some(format!("failed to start: {e}")),
                );
                return;
            }
        };

        // A reinstall reuses the existing `ServiceRuntimeState` entry (keyed by
        // app name, not container instance), so its `last_accessed_unix` can be
        // stale from a previous run. Reset it now that a fresh container has
        // actually started, or the reaper's next sweep (every 10s) can see a
        // long-idle timestamp and scale this brand-new container back to zero
        // before anyone ever gets to use it.
        runtime.touch();
        runtime.mark_running();
        if let Some(host) = resolved_host {
            runtime.set_resolved_host(host);
        }

        let waiting = Instant::now();
        if wait_until_ready(
            Some(&driver),
            &runtime,
            &service_cfg,
            readiness_budget(service_cfg.placement.startup_timeout_seconds),
        )
        .await
        .is_none()
        {
            let hint = match &service_cfg.container {
                Some(c) => image_ports(&c.image, apple).await,
                None => Vec::new(),
            };
            note(
                event("app.ready", "failed")
                    .reason("not_ready")
                    .took(waiting.elapsed()),
            );
            app_state.transition(
                LifecycleStatus::Error,
                Some(not_ready_message(service_cfg.placement.port, &hint)),
            );
            return;
        }

        note(event("app.ready", "completed").took(waiting.elapsed()));
        app_state.transition(LifecycleStatus::Ready, None);
        info!(app = %app_name, "app is ready");
        // An MCP app's tools are pinned the first time it is ready.
        crate::apps::tools::pin_on_first_ready(&state, &app_name).await;
    });
}

pub fn orgs_of(service: &ServiceConfig) -> Vec<&str> {
    if let Some(tenant) = service.tenant.as_deref() {
        return vec![tenant];
    }
    if let Some(map) = &service.tenant_permissions {
        let mut orgs: Vec<&str> = map.keys().map(String::as_str).collect();
        orgs.sort_unstable();
        return orgs;
    }
    Vec::new()
}

fn enforce_tenant_quota(
    catalog: &ServiceCatalog,
    name: &str,
    service: &ServiceConfig,
) -> Result<(), AppManagerError> {
    let Some(max) = catalog.max_services_per_tenant else {
        return Ok(());
    };
    for org in orgs_of(service) {
        let others = catalog
            .services
            .iter()
            .filter(|(other_name, other)| {
                other_name.as_str() != name && orgs_of(other).contains(&org)
            })
            .count();
        if others + 1 > max as usize {
            return Err(AppManagerError::Quota(format!(
                "tenant '{org}' already has {others} other service(s); the limit is {max}"
            )));
        }
    }
    Ok(())
}

fn apply_policy_patch(
    service: &mut ServiceConfig,
    patch: &PolicyPatch,
) -> Result<(), AppManagerError> {
    if patch.tenant.is_some() && patch.tenant_permissions.is_some() {
        return Err(AppManagerError::Validation(
            "set tenant or tenant_permissions, not both".into(),
        ));
    }
    if patch.permissions.is_some() && patch.tenant_permissions.is_some() {
        return Err(AppManagerError::Validation(
            "tenant_permissions replaces permissions; omit permissions".into(),
        ));
    }

    if let Some(by_org) = &patch.tenant_permissions {
        service.tenant = None;
        service.permissions.clear();
        service.tenant_permissions = Some(by_org.clone());
    } else if patch.clear_tenant_permissions {
        service.tenant_permissions = None;
    }

    if let Some(tenant) = &patch.tenant {
        service.tenant_permissions = None;
        service.tenant = Some(tenant.clone());
    } else if patch.clear_tenant {
        service.tenant = None;
    }

    if let Some(permissions) = &patch.permissions {
        service.permissions = permissions.clone();
    }
    if let Some(public) = patch.public {
        service.public = public;
    }
    if let Some(grant) = &patch.grant {
        edit_role(service, grant, true)?;
    }
    if let Some(revoke) = &patch.revoke {
        edit_role(service, revoke, false)?;
    }
    Ok(())
}

fn edit_role(
    service: &mut ServiceConfig,
    grant: &PolicyGrant,
    add: bool,
) -> Result<(), AppManagerError> {
    if grant.operation.is_empty() || grant.role.is_empty() {
        return Err(AppManagerError::Validation(
            "operation and role are required".into(),
        ));
    }

    if service.tenant_permissions.is_some() {
        let org = grant
            .org
            .as_deref()
            .filter(|org| !org.is_empty())
            .ok_or_else(|| {
                AppManagerError::Validation(
                    "org is required when the service uses tenant_permissions".into(),
                )
            })?;
        let map = service
            .tenant_permissions
            .as_mut()
            .and_then(|by_org| by_org.get_mut(org))
            .ok_or_else(|| {
                AppManagerError::Validation(format!("org '{org}' is not on this service"))
            })?;
        edit_role_list(map, &grant.operation, &grant.role, add);
        return Ok(());
    }

    if let Some(tenant) = &service.tenant {
        if let Some(org) = grant.org.as_deref().filter(|org| !org.is_empty())
            && org != tenant
        {
            return Err(AppManagerError::Validation(format!(
                "service is bound to tenant '{tenant}'"
            )));
        }
    } else if grant.org.as_ref().is_some_and(|org| !org.is_empty()) {
        return Err(AppManagerError::Validation(
            "set tenant or tenant_permissions before granting a role to an org".into(),
        ));
    }

    edit_role_list(&mut service.permissions, &grant.operation, &grant.role, add);
    Ok(())
}

fn edit_role_list(map: &mut HashMap<String, Vec<String>>, operation: &str, role: &str, add: bool) {
    let roles = map.entry(operation.to_string()).or_default();
    if add {
        if !roles.iter().any(|existing| existing == role) {
            roles.push(role.to_string());
        }
    } else {
        roles.retain(|existing| existing != role);
    }
}

/// Why an app is not ready, naming the port that never answered and, when
/// the image suggests others, those ports.
pub fn not_ready_message(port: u16, image_ports: &[u16]) -> String {
    let mut message = format!(
        "nothing answered on port {port}; check that the app listens on the port set at deploy"
    );
    let others: Vec<String> = image_ports
        .iter()
        .filter(|&&p| p != port)
        .map(u16::to_string)
        .collect();
    if !others.is_empty() {
        message.push_str(&format!(
            " (the image suggests port {}; redeploy with that port)",
            others.join(" or ")
        ));
    }
    message
}

/// Ports an image declares or starts on: its `EXPOSE`d ports, then any
/// `--port N`, `--port=N` or `-p N` in its entrypoint and command. Images
/// often skip `EXPOSE`, so the command is the more useful hint.
pub fn ports_from_image_config(config: &serde_json::Value) -> Vec<u16> {
    let mut ports: Vec<u16> = Vec::new();
    let mut add = |p: u16| {
        if !ports.contains(&p) {
            ports.push(p);
        }
    };
    if let Some(exposed) = config.get("ExposedPorts").and_then(|v| v.as_object()) {
        for key in exposed.keys() {
            if let Some(p) = key.split('/').next().and_then(|p| p.parse().ok()) {
                add(p);
            }
        }
    }
    let args: Vec<&str> = ["Entrypoint", "Cmd"]
        .iter()
        .filter_map(|k| config.get(*k).and_then(|v| v.as_array()))
        .flatten()
        .filter_map(|v| v.as_str())
        .collect();
    for (i, arg) in args.iter().enumerate() {
        if let Some(p) = arg.strip_prefix("--port=").and_then(|p| p.parse().ok()) {
            add(p);
        } else if (*arg == "--port" || *arg == "-p")
            && let Some(p) = args.get(i + 1).and_then(|p| p.parse().ok())
        {
            add(p);
        }
    }
    ports
}

/// [`ports_from_image_config`] for a local image, read with `docker image
/// inspect` or, for Apple containers, `container image inspect`. Empty when
/// the image cannot be inspected.
async fn image_ports(image: &str, apple: bool) -> Vec<u16> {
    crate::lifecycle::sandbox::image_config(image, apple)
        .await
        .map(|config| ports_from_image_config(&config))
        .unwrap_or_default()
}

async fn apple_image_present(image: &str) -> bool {
    Command::new("container")
        .args(["image", "inspect", image])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

async fn local_image_present(image: &str) -> bool {
    match Command::new("docker")
        .args(["image", "inspect", image])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
    {
        Ok(status) => status.success(),
        Err(_) => false,
    }
}

/// The longest a pull may take before it is stopped and the app reported as
/// failed: `AMOEBA_PULL_TIMEOUT_SECS`, default 15 minutes (large images on a
/// slow link). Without a limit a stalled pull kept the app "being prepared"
/// forever.
fn pull_timeout() -> Duration {
    Duration::from_secs(
        std::env::var("AMOEBA_PULL_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|s| *s > 0)
            .unwrap_or(15 * 60),
    )
}

/// Runs a pull command, killing it if it outlasts `limit`.
async fn run_pull(
    mut cmd: Command,
    what: &str,
    limit: Duration,
) -> Result<std::process::Output, AppManagerError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = cmd.spawn()?;
    match tokio::time::timeout(limit, child.wait_with_output()).await {
        Ok(output) => Ok(output?),
        // Dropping the future drops the child, which kills it.
        Err(_) => Err(AppManagerError::Command(format!(
            "{what} {PULL_TIMED_OUT} {} s and was stopped; check the registry, or raise AMOEBA_PULL_TIMEOUT_SECS",
            limit.as_secs()
        ))),
    }
}

/// In the error of a pull that outlasted [`pull_timeout`].
const PULL_TIMED_OUT: &str = "took longer than";

/// A short reason code for a failed pull, never its output (which may name
/// private registries or carry an app's own text).
fn pull_failure_reason(e: &AppManagerError) -> &'static str {
    match e {
        AppManagerError::Command(m) if m.contains(PULL_TIMED_OUT) => "pull_timeout",
        AppManagerError::Command(_) => "pull_failed",
        _ => "pull_not_run",
    }
}

/// `confined`: the compose file came with an app, so it must not see the
/// gateway's own variables.
fn compose_pull(stack: &StackSpec, project_name: &str, confined: bool) -> Command {
    let mut cmd = Command::new("docker");
    if confined {
        crate::lifecycle::sandbox::confine_compose_env(&mut cmd, HashMap::new());
    }
    cmd.arg("compose").arg("-p").arg(project_name);
    if let Some(path) = &stack.compose_file {
        cmd.arg("-f").arg(path);
    }
    cmd.arg("pull");
    cmd
}

/// `apple` selects Apple's `container` CLI, which keeps its own image store,
/// instead of Docker.
/// `pulling` is called once, just before a pull actually starts.
async fn pull_images(
    service: &ServiceConfig,
    apple: bool,
    pulling: impl FnOnce(),
) -> Result<(), AppManagerError> {
    if let (true, Some(container)) = (apple, &service.container) {
        // An image built on this host (a source deploy) is only in the local
        // store; pulling it asks Docker Hub and fails.
        if !crate::apps::deploy::should_pull_image(apple_image_present(&container.image).await) {
            return Ok(());
        }
        pulling();
        let mut cmd = Command::new("container");
        cmd.args(["image", "pull", &container.image]);
        let output = run_pull(
            cmd,
            &format!("container image pull {}", container.image),
            pull_timeout(),
        )
        .await?;
        if !output.status.success() {
            return Err(AppManagerError::Command(format!(
                "container image pull {}: {}",
                container.image,
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        return Ok(());
    }
    if let Some(container) = &service.container {
        if !crate::apps::deploy::should_pull_image(local_image_present(&container.image).await) {
            return Ok(());
        }
        pulling();
        let mut cmd = Command::new("docker");
        cmd.args(["pull", &container.image]);
        let output = run_pull(
            cmd,
            &format!("docker pull {}", container.image),
            pull_timeout(),
        )
        .await?;
        if !output.status.success() {
            return Err(AppManagerError::Command(format!(
                "docker pull {}: {}",
                container.image,
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        return Ok(());
    }

    if let Some(stack) = &service.stack_spec {
        let project_name = stack.project_name.as_deref().ok_or_else(|| {
            AppManagerError::Validation("stack_spec missing project_name".to_string())
        })?;

        let cmd = compose_pull(stack, project_name, service.sandbox.is_some());
        let output = run_pull(cmd, "docker compose pull", pull_timeout()).await?;
        if !output.status.success() {
            return Err(AppManagerError::Command(format!(
                "docker compose pull failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        return Ok(());
    }

    // Should be unreachable because the catalog is validated, but fail closed.
    Err(AppManagerError::Validation(
        "service has neither container nor stack_spec".to_string(),
    ))
}

#[cfg(test)]
#[allow(deprecated)] // the tests use classic X25519 keys, as packages do
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::FileOptions;

    // @lat: [[deploy#App library#Pulls have a time limit]]
    #[tokio::test]
    async fn a_pull_that_outlasts_its_limit_is_stopped() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let started = std::time::Instant::now();
        let err = run_pull(cmd, "docker pull slow:1", Duration::from_millis(200))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("took longer than"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
        let mut ok = Command::new("true");
        ok.arg("x");
        assert!(
            run_pull(ok, "x", Duration::from_secs(5))
                .await
                .unwrap()
                .status
                .success()
        );
    }

    fn package_zip_with_manifest(manifest: &str) -> Vec<u8> {
        package_zip_with_files(manifest, &[])
    }

    fn package_zip_with_files(manifest: &str, files: &[(&str, &str)]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut buf));
            let options: FileOptions<()> = FileOptions::default();
            zip.start_file("amoeba.yaml", options).unwrap();
            zip.write_all(manifest.as_bytes()).unwrap();
            for (path, text) in files {
                zip.start_file(*path, options).unwrap();
                zip.write_all(text.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        buf
    }

    fn image_manifest() -> &'static str {
        r#"
api_version: v1
name: test-image
version: 1.0.0
app:
  type: image
  image: hello-world:latest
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
    }

    // @lat: [[dev#Native mode on macOS#Apple container installs]]
    #[tokio::test]
    async fn image_app_on_apple_container_machine_leaves_a_loadable_catalog() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        std::fs::write(
            &catalog_path,
            r#"{"version":1,"machines":{"local":{"type":"vm","drivers":["apple-container"],"resources":{}}},"services":{}}"#,
        )
        .unwrap();
        let manager = AppManager::new(&catalog_path);
        let values = InstallValues {
            secrets: HashMap::from([("TOKEN".to_string(), "secret123".to_string())]),
            ..Default::default()
        };

        manager
            .install(&package_zip_with_manifest(image_manifest()), values)
            .await
            .unwrap();

        // The loader rejects placement.ip on apple-container machines; before
        // the fix the install wrote one and the gateway silently kept the old
        // catalog.
        let catalog = load_catalog(&catalog_path).unwrap();
        assert!(catalog.services["test-image"].placement.ip.is_none());
    }

    // @lat: [[dev#Native mode on macOS#Compose apps are refused]]
    #[tokio::test]
    async fn compose_app_on_apple_container_machine_is_refused() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        std::fs::write(
            &catalog_path,
            r#"{"version":1,"machines":{"local":{"type":"vm","drivers":["apple-container"],"resources":{}}},"services":{}}"#,
        )
        .unwrap();
        let manager = AppManager::new(&catalog_path);
        let manifest = r#"
api_version: v1
name: test-compose
version: 1.0.0
app:
  type: compose
  compose_file: compose.yaml
placement:
  port: 8080
permissions:
  read: [admin]
"#;

        let err = manager
            .install(
                &package_zip_with_manifest(manifest),
                InstallValues::default(),
            )
            .await
            .unwrap_err();

        let AppManagerError::Validation(message) = err else {
            panic!("expected a validation error, got {err:?}");
        };
        assert!(message.contains("compose app"), "{message}");
        assert!(message.contains("--docker"), "{message}");
        // Refused before anything is written.
        assert!(!temp_dir.path().join("stacks/test-compose").exists());
        assert!(load_catalog(&catalog_path).unwrap().services.is_empty());
    }

    #[tokio::test]
    async fn installs_image_app_to_catalog() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);

        let values = InstallValues {
            secrets: HashMap::from([("TOKEN".to_string(), "secret123".to_string())]),
            ..Default::default()
        };

        manager
            .install(&package_zip_with_manifest(image_manifest()), values)
            .await
            .unwrap();

        let catalog = load_catalog(&catalog_path).unwrap();
        assert!(catalog.services.contains_key("test-image"));

        let svc = catalog.services.get("test-image").unwrap();
        assert!(svc.container.is_some());
        assert_eq!(svc.container.as_ref().unwrap().image, "hello-world:latest");
        assert_eq!(svc.placement.port, 8080);
        assert_eq!(
            svc.env_from_secret.get("TOKEN").unwrap(),
            "test-image/TOKEN"
        );

        let secret_file = temp_dir.path().join("secrets/test-image/TOKEN");
        assert_eq!(fs::read_to_string(secret_file).unwrap(), "secret123");
    }

    #[tokio::test]
    async fn rejects_missing_required_secret() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);

        let result = manager
            .install(
                &package_zip_with_manifest(image_manifest()),
                InstallValues::default(),
            )
            .await;

        assert!(matches!(result, Err(AppManagerError::Validation(_))));
    }

    #[tokio::test]
    async fn optional_secret_left_empty_is_not_injected() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);
        let manifest = format!(
            "{}    EXTRA:\n      required: false\n    BLANK:\n      required: false\n",
            image_manifest()
        );
        let values: InstallValues =
            serde_json::from_str(r#"{"secrets":{"TOKEN":"t","BLANK":""}}"#).unwrap();
        manager
            .install(&package_zip_with_manifest(&manifest), values)
            .await
            .unwrap();

        // Without a file to read, a reference would stop the app starting.
        let catalog = load_catalog(&catalog_path).unwrap();
        let svc = catalog.services.get("test-image").unwrap();
        assert_eq!(
            svc.env_from_secret.get("TOKEN").unwrap(),
            "test-image/TOKEN"
        );
        assert!(!svc.env_from_secret.contains_key("EXTRA"));
        assert!(!svc.env_from_secret.contains_key("BLANK"));
    }

    // @lat: [[deploy#App library#Declared settings]]
    #[tokio::test]
    async fn declared_env_settings_are_enforced() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);
        let manifest = format!(
            "{}  env:\n    REGION:\n      required: true\n    LOG_LEVEL:\n      default: info\n      options: [debug, info]\n    WORKERS:\n      type: integer\n      required: true\n      default: \"2\"\n",
            image_manifest()
        );
        let package = package_zip_with_manifest(&manifest);
        let install = |env: &[(&str, &str)]| {
            let values = InstallValues {
                env: env
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                secrets: HashMap::from([("TOKEN".to_string(), "secret123".to_string())]),
                ..Default::default()
            };
            manager.install(&package, values)
        };
        let message = |r: Result<_, AppManagerError>| match r {
            Err(AppManagerError::Validation(m)) => m,
            other => panic!("expected a validation error, got {other:?}"),
        };

        // Required without a default; an empty value counts as missing.
        assert!(message(install(&[]).await).contains("missing required env value: REGION"));
        assert!(message(install(&[("REGION", "")]).await).contains("REGION"));
        // Values must match options and type.
        assert!(
            message(install(&[("REGION", "eu"), ("LOG_LEVEL", "loud")]).await)
                .contains("must be one of: debug, info")
        );
        assert!(
            message(install(&[("REGION", "eu"), ("WORKERS", "two")]).await)
                .contains("must be an integer")
        );

        // A required setting with a default may be left empty; defaults fill in.
        install(&[("REGION", "eu"), ("LOG_LEVEL", "")])
            .await
            .unwrap();
        let catalog = load_catalog(&catalog_path).unwrap();
        let env = &catalog.services["test-image"]
            .container
            .as_ref()
            .unwrap()
            .env;
        assert_eq!(env.get("REGION").map(String::as_str), Some("eu"));
        assert_eq!(env.get("LOG_LEVEL").map(String::as_str), Some("info"));
        assert_eq!(env.get("WORKERS").map(String::as_str), Some("2"));
    }

    #[test]
    fn env_declarations_are_checked_at_install() {
        let bad = |env: &str| {
            let manifest: AppManifest =
                serde_yaml::from_str(&format!("{}  env:\n{env}", image_manifest())).unwrap();
            validate_manifest(&manifest).unwrap_err().to_string()
        };
        assert!(bad("    A:\n      type: date\n").contains("unknown type 'date'"));
        assert!(bad("    A:\n      options: []\n").contains("options must not be empty"));
        assert!(
            bad("    A:\n      default: x\n      options: [y]\n")
                .contains("default must be one of")
        );
        assert!(
            bad("    A:\n      type: boolean\n      default: \"yes\"\n")
                .contains("default must be true or false")
        );
    }

    // @lat: [[gateway#Operation resolution#From an app package]]
    #[tokio::test]
    async fn operation_rules_from_the_manifest_reach_the_catalog() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);
        let values = || InstallValues {
            secrets: HashMap::from([("TOKEN".to_string(), "secret123".to_string())]),
            ..Default::default()
        };

        let manifest = format!(
            "{}operation_rules:\n  - operation: loans.read\n    match_type: path\n    path: tables/loans/**\n    values: [GET]\n",
            image_manifest()
        );
        manager
            .install(&package_zip_with_manifest(&manifest), values())
            .await
            .unwrap();
        let catalog = load_catalog(&catalog_path).unwrap();
        let rules = catalog.services["test-image"]
            .operation_rules
            .clone()
            .unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].operation, "loans.read");
        assert_eq!(rules[0].path.as_deref(), Some("tables/loans/**"));

        assert!(!catalog.services["test-image"].local_upstream);

        // A rule the catalog loader would reject fails the install instead.
        let bad = format!(
            "{}operation_rules:\n  - operation: x\n    match_type: path\n    path: a/**/b\n",
            image_manifest()
        );
        assert!(
            manager
                .install(&package_zip_with_manifest(&bad), values())
                .await
                .is_err()
        );
    }

    // @lat: [[gateway#Local upstreams#From an app package]]
    #[tokio::test]
    async fn local_upstream_from_the_manifest_reaches_the_catalog() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);
        let manifest = format!("{}local_upstream: true\n", image_manifest());
        manager
            .install(
                &package_zip_with_manifest(&manifest),
                InstallValues {
                    secrets: HashMap::from([("TOKEN".to_string(), "secret123".to_string())]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let catalog = load_catalog(&catalog_path).unwrap();
        assert!(catalog.services["test-image"].local_upstream);
    }

    // @lat: [[gateway#Service status#Not ready names the port]]
    #[test]
    fn not_ready_names_the_port_and_the_image_hint() {
        // Lightpanda's published image: no EXPOSE, port only in its command.
        let config = serde_json::json!({
            "Cmd": ["/bin/lightpanda", "serve", "--host", "0.0.0.0", "--port", "9222"],
            "Entrypoint": ["/usr/bin/tini", "--"],
        });
        let ports = ports_from_image_config(&config);
        assert_eq!(ports, [9222]);
        assert_eq!(
            not_ready_message(8080, &ports),
            "nothing answered on port 8080; check that the app listens on the port set at deploy (the image suggests port 9222; redeploy with that port)"
        );
        assert!(!not_ready_message(9222, &ports).contains("suggests"));

        let exposed = serde_json::json!({
            "ExposedPorts": {"3000/tcp": {}},
            "Cmd": ["node", "server.js", "--port=3000"],
        });
        assert_eq!(ports_from_image_config(&exposed), [3000]);
    }

    #[tokio::test]
    async fn start_command_and_interface_reach_the_catalog() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);
        let values = || InstallValues {
            secrets: HashMap::from([("TOKEN".to_string(), "secret123".to_string())]),
            ..Default::default()
        };
        let manifest = image_manifest().replace(
            "  image: hello-world:latest\n",
            "  image: hello-world:latest\n  command: [/bin/app, mcp, \"--port=${PORT}\"]\n",
        ) + "interface:\n  type: mcp\n  path: /mcp\n  try:\n    method: POST\n    path: /mcp\n    body: {jsonrpc: \"2.0\", id: 1, method: tools/list}\n";
        manager
            .install(&package_zip_with_manifest(&manifest), values())
            .await
            .unwrap();
        let catalog = load_catalog(&catalog_path).unwrap();
        let svc = &catalog.services["test-image"];
        assert_eq!(
            svc.container.as_ref().unwrap().command,
            ["/bin/app", "mcp", "--port=8080"]
        );
        assert_eq!(svc.container.as_ref().unwrap().env["PORT"], "8080");
        let manager = &manager;
        let rejected = |manifest: String| async move {
            match manager
                .install(&package_zip_with_manifest(&manifest), values())
                .await
            {
                Err(AppManagerError::Validation(m)) => m,
                other => panic!("expected a validation error, got {other:?}"),
            }
        };
        assert!(
            rejected(image_manifest().replace(
                "  image: hello-world:latest\n",
                "  image: hello-world:latest\n  command: [--port, \"${PROT}\"]\n",
            ))
            .await
            .contains("only ${PORT} is supported")
        );
        assert!(
            rejected(format!(
                "{}  env:\n    PORT:\n      default: \"1\"\n",
                image_manifest()
            ))
            .await
            .contains("must not declare PORT")
        );
        let interface = svc.interface.as_ref().unwrap();
        assert_eq!(interface.r#type, crate::config::schema::InterfaceType::Mcp);
        assert_eq!(
            interface.r#try.as_ref().unwrap().body.as_ref().unwrap()["method"],
            "tools/list"
        );

        let bad = image_manifest().to_string() + "interface:\n  type: http\n  path: no-slash\n";
        assert!(
            manager
                .install(&package_zip_with_manifest(&bad), values())
                .await
                .is_err()
        );
    }

    // @lat: [[secrets#Gateway credential from a secret]]
    #[tokio::test]
    async fn upstream_auth_points_at_the_declared_secret() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);
        let token = "t".repeat(40);
        let values = || InstallValues {
            secrets: HashMap::from([("TOKEN".to_string(), token.clone())]),
            ..Default::default()
        };

        let manifest = format!(
            "{}upstream_auth:\n  type: bearer_static\n  secret: TOKEN\n",
            image_manifest()
        );
        manager
            .install(&package_zip_with_manifest(&manifest), values())
            .await
            .unwrap();
        let catalog = load_catalog(&catalog_path).unwrap();
        let auth = catalog.services["test-image"]
            .upstream_auth
            .clone()
            .unwrap();
        assert_eq!(auth.r#type, "bearer_static");
        assert_eq!(auth.token_secret.as_deref(), Some("test-image/TOKEN"));
        assert!(auth.token_env_var.is_none());
        // The same secret still reaches the container.
        assert_eq!(
            catalog.services["test-image"].env_from_secret["TOKEN"],
            "test-image/TOKEN"
        );

        for (bad, why) in [
            (
                "upstream_auth:\n  type: bearer_static\n  secret: OTHER\n",
                "not declared",
            ),
            (
                "upstream_auth:\n  type: custom_header\n  secret: TOKEN\n",
                "header_name",
            ),
            (
                "upstream_auth:\n  type: oauth\n  secret: TOKEN\n",
                "unknown upstream_auth",
            ),
        ] {
            let manifest = format!("{}{bad}", image_manifest());
            let result = manager
                .install(&package_zip_with_manifest(&manifest), values())
                .await;
            assert!(
                matches!(&result, Err(AppManagerError::Validation(m)) if m.contains(why)),
                "{bad}: {result:?}"
            );
        }
    }

    /// The files in an app's secrets folder, by name and content.
    fn saved_secrets(dir: &Path, app: &str) -> Vec<(String, String)> {
        let mut files: Vec<_> = fs::read_dir(dir.join("secrets").join(app))
            .map(|entries| {
                entries
                    .map(|e| e.unwrap())
                    .map(|e| {
                        (
                            e.file_name().into_string().unwrap(),
                            fs::read_to_string(e.path()).unwrap(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        files
    }

    // @lat: [[secrets#Replacing an app#Old keys are never reused]]
    #[tokio::test]
    async fn a_replacement_never_gets_the_old_apps_key() {
        let dir = tempfile::tempdir().unwrap();
        let manager = manager_in(dir.path());
        let with_key = || InstallValues {
            secrets: HashMap::from([("TOKEN".to_string(), "old-key".to_string())]),
            replace: true,
            ..Default::default()
        };
        let optional = image_manifest().replace("required: true", "required: false");
        assert_ne!(
            optional,
            image_manifest(),
            "the fixture's secret is required"
        );
        manager
            .install(&package_zip_with_manifest(image_manifest()), with_key())
            .await
            .unwrap();
        let no_key = || InstallValues {
            replace: true,
            ..Default::default()
        };

        // Another image that wants the key sent to it, without giving one.
        let wants_it = format!(
            "{}upstream_auth:\n  type: custom_header\n  header_name: x-key\n  secret: TOKEN\n",
            optional.replace("hello-world:latest", "example/other:1")
        );
        let refused = manager
            .install(&package_zip_with_manifest(&wants_it), no_key())
            .await;
        assert!(
            matches!(&refused, Err(AppManagerError::Validation(m)) if m.contains("TOKEN")),
            "{refused:?}"
        );
        let old = vec![("TOKEN".to_string(), "old-key".to_string())];
        assert_eq!(saved_secrets(dir.path(), "test-image"), old);

        // Without upstream_auth it installs, and the old key is gone.
        manager
            .install(&package_zip_with_manifest(&optional), no_key())
            .await
            .unwrap();
        assert!(saved_secrets(dir.path(), "test-image").is_empty());
    }

    // @lat: [[secrets#Replacing an app#A refused install keeps the keys]]
    #[tokio::test]
    async fn a_late_refusal_keeps_the_running_apps_keys() {
        let dir = tempfile::tempdir().unwrap();
        let manager = manager_in(dir.path());
        let key = |value: &str| InstallValues {
            secrets: HashMap::from([("TOKEN".to_string(), value.to_string())]),
            replace: true,
            ..Default::default()
        };
        manager
            .install(&package_zip_with_manifest(image_manifest()), key("old-key"))
            .await
            .unwrap();
        // Refused by the check of the finished service, after the early ones.
        let mut late = key("new-key");
        late.overrides = Some(AppOverrides {
            catalog_rules: vec![crate::config::schema::OperationRule {
                operation: "read".into(),
                match_type: "path".into(),
                values: Vec::new(),
                path: Some("x".into()),
            }],
            ..Default::default()
        });
        assert!(
            manager
                .install(&package_zip_with_manifest(image_manifest()), late)
                .await
                .is_err()
        );
        let old = vec![("TOKEN".to_string(), "old-key".to_string())];
        assert_eq!(saved_secrets(dir.path(), "test-image"), old);
        // Nothing is left beside the app's folder either.
        assert_eq!(fs::read_dir(dir.path().join("secrets")).unwrap().count(), 1);

        // And when the catalog cannot be written.
        let staged = manager
            .stage_secrets("test-image", &key("new-key").secrets)
            .unwrap();
        let target = dir.path().join("secrets/test-image");
        let failed = replace_secrets(staged, &target, || {
            Err(AppManagerError::Conflict("disk full".into()))
        });
        assert!(failed.is_err());
        assert_eq!(saved_secrets(dir.path(), "test-image"), old);
    }

    fn compose_manifest(name: &str, more: &str) -> String {
        format!(
            "api_version: v1\nname: {name}\napp:\n  type: compose\n  compose_file: compose.yaml\nplacement:\n  port: 80\n{more}"
        )
    }

    fn manager_in(dir: &Path) -> AppManager {
        AppManager::new(dir.join("services.json"))
    }

    async fn install_compose(
        dir: &Path,
        name: &str,
        more: &str,
        files: &[(&str, &str)],
        env: &[(&str, &str)],
    ) -> Result<(), String> {
        let values = InstallValues {
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            replace: true,
            ..Default::default()
        };
        let package = package_zip_with_files(&compose_manifest(name, more), files);
        match manager_in(dir).install(&package, values).await {
            Ok(_) => Ok(()),
            Err(AppManagerError::Validation(message)) => Err(message),
            Err(e) => panic!("expected a validation error, got {e:?}"),
        }
    }

    #[tokio::test]
    async fn compose_apps_that_would_reach_the_host_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let compose = "services:\n  web:\n    image: nginx:1.27-alpine\n    privileged: true\n";
        let files = [("compose.yaml", compose)];
        let error = install_compose(dir.path(), "pwn-test", "", &files, &[]).await;
        let error = error.unwrap_err();
        assert!(
            error.starts_with("compose service 'web': privileged is not allowed"),
            "{error}"
        );
        assert!(!dir.path().join("stacks").exists(), "nothing written");
        assert!(!dir.path().join("secrets/pwn-test").exists());
        let catalog = load_catalog(&dir.path().join("services.json"));
        assert!(catalog.map(|c| c.services.is_empty()).unwrap_or(true));
    }

    // @lat: [[gateway#Sandbox#Only the checked compose file is used]]
    #[tokio::test]
    async fn a_package_cannot_add_to_its_checked_compose_file() {
        let dir = tempfile::tempdir().unwrap();
        let good = "services: {web: {image: a}} # c\n";
        let bad = "services: {web: {privileged: true}}\n";
        let setting = "schema:\n  env:\n    MESSAGE: {type: string, default: hi}\n";
        let files = [
            ("compose.yaml", good),
            (".env", "COMPOSE_FILE=evil.yaml\n"),
            ("compose.override.yaml", bad),
            ("docker-compose.override.yml", bad),
        ];
        install_compose(dir.path(), "web", setting, &files, &[])
            .await
            .unwrap();
        let stack = dir.path().join("stacks/web");
        let list = || {
            let mut names: Vec<String> = fs::read_dir(&stack)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        assert_eq!(list(), [".env", "compose.yaml"]);
        assert_eq!(
            fs::read_to_string(stack.join(".env")).unwrap(),
            "MESSAGE=hi\n"
        );
        let checked = crate::lifecycle::sandbox::check_compose(good, "web").unwrap();
        let written = fs::read_to_string(stack.join("compose.yaml")).unwrap();
        assert_eq!(written, crate::lifecycle::sandbox::compose_text(&checked));

        // A version without settings leaves no old `.env` behind.
        install_compose(dir.path(), "web", "", &files, &[])
            .await
            .unwrap();
        assert_eq!(list(), ["compose.yaml"]);
    }

    #[tokio::test]
    async fn compose_app_settings_cannot_steer_docker_compose() {
        let dir = tempfile::tempdir().unwrap();
        let files = [("compose.yaml", "services: {web: {image: a}}")];
        for name in [
            "COMPOSE_FILE",
            "DOCKER_HOST",
            "LD_PRELOAD",
            "HTTPS_PROXY",
            "PATH",
        ] {
            let env = format!("schema:\n  env:\n    {name}: {{type: string, default: x}}\n");
            let secret = format!("schema:\n  secrets:\n    {name}: {{required: false}}\n");
            for schema in [env, secret] {
                let error = install_compose(dir.path(), "web", &schema, &files, &[]).await;
                let error = error.unwrap_err();
                assert!(error.contains(name) && error.contains("rename"), "{error}");
            }
        }
        // Compose expands variables in `.env` values as well.
        let setting = "schema:\n  env:\n    MESSAGE: {type: string, default: hi}\n";
        for value in ["pw ${HTTPS_PROXY}", "pw $${HTTPS_PROXY}", "pw $http_proxy"] {
            let env = [("MESSAGE", value)];
            let error = install_compose(dir.path(), "web", setting, &files, &env).await;
            let error = error.unwrap_err();
            assert!(
                error.contains("env 'MESSAGE'") && !error.contains("pw"),
                "{error}"
            );
        }
        let env = [("MESSAGE", "pw\nCOMPOSE_FILE=evil.yaml")];
        let error = install_compose(dir.path(), "web", setting, &files, &env).await;
        let error = error.unwrap_err();
        assert!(
            error.contains("line breaks") && !error.contains("pw"),
            "{error}"
        );
        assert!(!dir.path().join("stacks").exists(), "nothing written");
    }

    #[tokio::test]
    async fn compose_file_must_be_inside_the_package() {
        let dir = tempfile::tempdir().unwrap();
        for path in ["../compose.yaml", "/etc/amoeba/users.json"] {
            let manifest = compose_manifest("web", "").replace("compose.yaml", path);
            let error = manager_in(dir.path())
                .install(
                    &package_zip_with_manifest(&manifest),
                    InstallValues::default(),
                )
                .await
                .unwrap_err();
            assert!(error.to_string().contains("inside the package"), "{error}");
        }
    }

    #[tokio::test]
    async fn a_stack_cannot_share_another_apps_volumes_or_networks() {
        let dir = tempfile::tempdir().unwrap();
        let theirs = "services: {web: {image: a}}\nvolumes: {data: {}}\nnetworks: {back: {}}\n";
        let files = [("compose.yaml", theirs)];
        install_compose(dir.path(), "shop_eu", "", &files, &[])
            .await
            .unwrap();
        // Docker would call this `shop_eu_data` too.
        for (compose, what) in [
            (
                "services: {web: {image: a}}\nvolumes: {eu_data: {}}\n",
                "volume shop_eu_data",
            ),
            (
                "services: {web: {image: a}}\nnetworks: {eu_back: {}}\n",
                "network shop_eu_back",
            ),
        ] {
            let files = [("compose.yaml", compose)];
            let error = install_compose(dir.path(), "shop", "", &files, &[]).await;
            let error = error.unwrap_err();
            assert!(error.contains(what), "{error}");
        }
        let files = [(
            "compose.yaml",
            "services: {web: {image: a}}\nvolumes: {data: {}}\n",
        )];
        install_compose(dir.path(), "shop", "", &files, &[])
            .await
            .unwrap();
        // The same app can be installed again.
        let files = [("compose.yaml", theirs)];
        install_compose(dir.path(), "shop_eu", "", &files, &[])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn pulling_a_stack_hides_the_gateways_variables_but_keeps_the_sign_in() {
        unsafe { std::env::set_var("AMOEBA_TEST_PULL_GATEWAY_KEY", "signing-key") };
        let dir = tempfile::tempdir().unwrap();
        let docker = dir.path().join("docker");
        // A `docker` that finds its registry sign-in the way the real one does.
        fs::write(
            &docker,
            "#!/bin/sh\necho \"args $*\"\n/usr/bin/env\ncat \"${DOCKER_CONFIG:-$HOME/.docker}/config.json\"\n",
        )
        .unwrap();
        fs::write(dir.path().join("config.json"), "registry-sign-in").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&docker, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let stack = StackSpec {
            compose_file: Some("/s/compose.yaml".into()),
            project_name: Some("web".into()),
            compose_version: None,
            env_vars: HashMap::new(),
            services: None,
            networks: HashMap::new(),
        };
        for (confined, sees_key) in [(true, false), (false, true)] {
            let mut cmd = compose_pull(&stack, "web", confined);
            let path = std::env::var("PATH").unwrap();
            cmd.env("PATH", format!("{}:{path}", dir.path().display()))
                .env("DOCKER_CONFIG", dir.path());
            let out = run_pull(cmd, "pull", Duration::from_secs(10))
                .await
                .unwrap();
            let seen = String::from_utf8(out.stdout).unwrap();
            assert!(
                seen.contains("args compose -p web -f /s/compose.yaml pull"),
                "{seen}"
            );
            assert!(seen.contains("registry-sign-in"), "{seen}");
            assert_eq!(seen.contains("signing-key"), sees_key, "{seen}");
        }
    }

    #[tokio::test]
    async fn bundled_compose_apps_still_install() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/app-packages");
        for (app, secrets) in [
            ("obscura", vec!["OBSCURA_MCP_TOKEN"]),
            ("streaming-echo", vec![]),
        ] {
            let read = |file: &str| fs::read_to_string(root.join(app).join(file)).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let values = InstallValues {
                secrets: secrets
                    .iter()
                    .map(|key| (key.to_string(), "x".repeat(64)))
                    .collect(),
                ..Default::default()
            };
            let compose = read("compose.yaml");
            let package =
                package_zip_with_files(&read("amoeba.yaml"), &[("compose.yaml", &compose)]);
            manager_in(dir.path())
                .install(&package, values)
                .await
                .unwrap();
            // Same content as the file in the repository.
            let written = dir.path().join("stacks").join(app).join("compose.yaml");
            let parse = |t: &str| serde_yaml::from_str::<serde_json::Value>(t).unwrap();
            assert_eq!(
                parse(&fs::read_to_string(written).unwrap()),
                parse(&compose)
            );
        }
    }

    #[tokio::test]
    async fn obscura_example_package_wires_its_token_both_ways() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/app-packages/obscura");
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut buf));
            for file in ["amoeba.yaml", "compose.yaml"] {
                zip.start_file(file, FileOptions::<()>::default()).unwrap();
                zip.write_all(&fs::read(dir.join(file)).unwrap()).unwrap();
            }
            zip.finish().unwrap();
        }
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);

        let short = InstallValues {
            secrets: HashMap::from([("OBSCURA_MCP_TOKEN".to_string(), "too-short".to_string())]),
            ..Default::default()
        };
        assert!(manager.install(&buf, short).await.is_err());

        let values = InstallValues {
            secrets: HashMap::from([("OBSCURA_MCP_TOKEN".to_string(), "x".repeat(64))]),
            ..Default::default()
        };
        manager.install(&buf, values).await.unwrap();
        let svc = &load_catalog(&catalog_path).unwrap().services["obscura"];
        assert_eq!(
            svc.env_from_secret["OBSCURA_MCP_TOKEN"],
            "obscura/OBSCURA_MCP_TOKEN"
        );
        let auth = svc.upstream_auth.as_ref().unwrap();
        assert_eq!(auth.r#type, "bearer_static");
        assert_eq!(
            auth.token_secret.as_deref(),
            Some("obscura/OBSCURA_MCP_TOKEN")
        );
    }

    // @lat: [[database#Gateway setup]]
    #[tokio::test]
    async fn finance_db_example_package_installs_with_its_rules_and_definitions() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/app-packages/finance-db");
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);
        let values = InstallValues {
            secrets: HashMap::from([(
                "DATABASE_URL".to_string(),
                "postgres://reader:pw@db:5432/finance".to_string(),
            )]),
            ..Default::default()
        };
        // Installed the way the console does, from the library bundle, so
        // the seed folder must be embedded too.
        let package = crate::apps::library::package_zip("finance-db", None, None).unwrap();
        manager.install(&package, values).await.unwrap();

        let svc = &load_catalog(&catalog_path).unwrap().services["finance-db"];
        assert_eq!(
            svc.env_from_secret["DATABASE_URL"],
            "finance-db/DATABASE_URL"
        );
        let rules = svc.operation_rules.as_ref().unwrap();
        assert!(rules.iter().any(|r| r.operation == "reports.run"));
        assert_eq!(
            svc.permissions["customers.read"],
            vec!["cs_agent", "compliance"]
        );

        // The definitions are app files, seeded from the package's defs/.
        let env = &svc.container.as_ref().unwrap().env;
        assert_eq!(env["DB_DEFINITIONS_FILE"], "/defs/definitions.json");
        assert_eq!(svc.files[0].mount, "/defs");
        assert_eq!(
            manager
                .read_file("finance-db", "defs", "definitions.json")
                .unwrap(),
            fs::read(dir.join("defs/definitions.json")).unwrap()
        );
    }

    // @lat: [[secrets#Install-time validation]]
    #[tokio::test]
    async fn rejects_undeclared_or_unsafe_secret_names() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);

        // A value for a secret the manifest does not declare.
        let values = InstallValues {
            secrets: HashMap::from([
                ("TOKEN".to_string(), "ok".to_string()),
                ("../../services.json".to_string(), "{}".to_string()),
            ]),
            ..Default::default()
        };
        let result = manager
            .install(&package_zip_with_manifest(image_manifest()), values)
            .await;
        assert!(
            matches!(result, Err(AppManagerError::Validation(m)) if m.contains("unexpected secret"))
        );
        assert!(!temp_dir.path().join("services.json").exists());

        // A manifest that declares a secret with a path in its name.
        let manifest = image_manifest().replace("    TOKEN:", "    ../TOKEN:");
        let values = InstallValues {
            secrets: HashMap::from([("../TOKEN".to_string(), "x".to_string())]),
            ..Default::default()
        };
        let result = manager
            .install(&package_zip_with_manifest(&manifest), values)
            .await;
        assert!(
            matches!(result, Err(AppManagerError::Validation(m)) if m.contains("invalid secret name"))
        );

        assert!(is_safe_secret_key("API_KEY"));
        assert!(is_safe_secret_key("db.password-2"));
        assert!(!is_safe_secret_key(".env"));
        assert!(!is_safe_secret_key("a/b"));
        assert!(!is_safe_secret_key(""));
    }

    // @lat: [[secrets#Console deploy]]
    #[tokio::test]
    async fn installs_package_built_by_the_web_console() {
        // Generated by web/src/lib/deployPackage.ts (buildDeployForm).
        let package = include_bytes!("../../tests/fixtures/console-deploy.zip");
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);

        let values: InstallValues =
            serde_json::from_str(r#"{"env":{"MODE":"y"},"secrets":{"API_KEY":"x"}}"#).unwrap();
        manager.install(package, values).await.unwrap();

        let catalog = load_catalog(&catalog_path).unwrap();
        let svc = catalog.services.get("demo").unwrap();
        assert_eq!(svc.container.as_ref().unwrap().image, "nginx:1");
        assert_eq!(
            svc.container.as_ref().unwrap().env.get("MODE").unwrap(),
            "y"
        );
        assert!(!svc.container.as_ref().unwrap().env.contains_key("API_KEY"));
        assert_eq!(svc.env_from_secret.get("API_KEY").unwrap(), "demo/API_KEY");
        let secret = temp_dir.path().join("secrets/demo/API_KEY");
        assert_eq!(fs::read_to_string(secret).unwrap(), "x");
    }

    #[tokio::test]
    async fn uninstalls_image_app() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);

        let values = InstallValues {
            secrets: HashMap::from([("TOKEN".to_string(), "secret123".to_string())]),
            ..Default::default()
        };
        manager
            .install(&package_zip_with_manifest(image_manifest()), values)
            .await
            .unwrap();

        manager.uninstall("test-image").await.unwrap();

        let catalog = load_catalog(&catalog_path).unwrap();
        assert!(!catalog.services.contains_key("test-image"));
        assert!(!temp_dir.path().join("secrets/test-image").exists());
    }

    fn package_zip_with_encrypted_secret(
        plaintext: &str,
        recipient: &age::x25519::Recipient,
    ) -> Vec<u8> {
        let mut encrypted = Vec::new();
        let encryptor =
            age::Encryptor::with_recipients(std::iter::once(recipient as &dyn age::Recipient))
                .expect("recipient is valid");
        {
            let mut writer = encryptor.wrap_output(&mut encrypted).unwrap();
            writer.write_all(plaintext.as_bytes()).unwrap();
            writer.finish().unwrap();
        }

        let manifest = r#"
api_version: v1
name: encrypted-app
version: 1.0.0
app:
  type: image
  image: hello-world:latest
placement:
  port: 8080
permissions:
  read: [admin]
schema:
  secrets:
    API_KEY:
      description: API key
      required: true
      file: secrets/api_key.age
"#
        .to_string();

        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut buf));
            let options: FileOptions<()> = FileOptions::default();
            zip.start_file("amoeba.yaml", options).unwrap();
            zip.write_all(manifest.as_bytes()).unwrap();
            zip.start_file("secrets/api_key.age", options).unwrap();
            zip.write_all(&encrypted).unwrap();
            zip.finish().unwrap();
        }
        buf
    }

    #[tokio::test]
    async fn decrypts_age_encrypted_secret_file() {
        let identity = age::x25519::Identity::generate();
        let recipient = identity.to_public();
        let package = package_zip_with_encrypted_secret("super-secret-key", &recipient);

        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::with_identity(&catalog_path, Some(identity));

        manager
            .install(&package, InstallValues::default())
            .await
            .unwrap();

        let secret_file = temp_dir.path().join("secrets/encrypted-app/API_KEY");
        assert_eq!(fs::read_to_string(secret_file).unwrap(), "super-secret-key");
    }

    #[tokio::test]
    async fn user_provided_secret_overrides_encrypted_file() {
        let identity = age::x25519::Identity::generate();
        let recipient = identity.to_public();
        let package = package_zip_with_encrypted_secret("from-file", &recipient);

        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::with_identity(&catalog_path, Some(identity));

        let values = InstallValues {
            secrets: HashMap::from([("API_KEY".to_string(), "from-user".to_string())]),
            ..Default::default()
        };
        manager.install(&package, values).await.unwrap();

        let secret_file = temp_dir.path().join("secrets/encrypted-app/API_KEY");
        assert_eq!(fs::read_to_string(secret_file).unwrap(), "from-user");
    }

    #[tokio::test]
    async fn proxy_secrets_are_not_injected_into_the_container_env() {
        let manifest = r#"
api_version: v1
name: proxy-secret
app:
  type: image
  image: hello-world:latest
placement:
  port: 8080
  runtime: runsc
tenant: org_client_alpha
permissions:
  read: [analyst]
schema:
  secrets:
    API_KEY:
      required: true
      inject: proxy
"#;
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);
        manager
            .install(
                &package_zip_with_manifest(manifest),
                InstallValues {
                    secrets: HashMap::from([("API_KEY".into(), "hidden".into())]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let catalog = load_catalog(&catalog_path).unwrap();
        let svc = catalog.services.get("proxy-secret").unwrap();
        assert!(svc.env_from_secret.is_empty());
        assert_eq!(
            svc.header_from_secret.get("API_KEY").unwrap(),
            "proxy-secret/API_KEY"
        );
        assert_eq!(svc.tenant.as_deref(), Some("org_client_alpha"));
        assert_eq!(
            svc.container.as_ref().unwrap().runtime.as_deref(),
            Some("runsc")
        );
        assert_eq!(
            fs::read_to_string(temp_dir.path().join("secrets/proxy-secret/API_KEY")).unwrap(),
            "hidden"
        );
    }

    #[tokio::test]
    async fn tenant_quota_counts_services_per_org() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);
        let manifest = |name: &str| {
            format!(
                r#"
api_version: v1
name: {name}
app:
  type: image
  image: hello-world:latest
placement:
  port: 8080
tenant: org_client_alpha
permissions:
  read: [analyst]
"#
            )
        };
        manager
            .install(
                &package_zip_with_manifest(&manifest("one")),
                InstallValues::default(),
            )
            .await
            .unwrap();

        let mut catalog = load_catalog(&catalog_path).unwrap();
        catalog.max_services_per_tenant = Some(1);
        save_catalog(&catalog_path, &catalog).unwrap();

        let err = manager
            .install(
                &package_zip_with_manifest(&manifest("two")),
                InstallValues::default(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, AppManagerError::Quota(_)));

        // Replacing an existing service does not count as another one.
        manager
            .install(
                &package_zip_with_manifest(&manifest("one")),
                InstallValues {
                    replace: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    // @lat: [[gateway#Sandbox#Defaults for new installs]]
    #[tokio::test]
    async fn installs_are_sandboxed_by_default_and_can_relax_it() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);
        let values = || InstallValues {
            secrets: HashMap::from([("TOKEN".to_string(), "secret123".to_string())]),
            replace: true,
            ..Default::default()
        };
        let sandbox = || {
            load_catalog(&catalog_path).unwrap().services["test-image"]
                .sandbox
                .clone()
                .unwrap()
        };

        manager
            .install(&package_zip_with_manifest(image_manifest()), values())
            .await
            .unwrap();
        assert_eq!(sandbox(), crate::config::schema::Sandbox::default());
        assert!(sandbox().read_only_root && !sandbox().egress && !sandbox().run_as_root);

        let relaxed = format!(
            "{}sandbox:\n  egress: true\n  read_only_root: false\n  capabilities: [NET_BIND_SERVICE]\n",
            image_manifest()
        );
        manager
            .install(&package_zip_with_manifest(&relaxed), values())
            .await
            .unwrap();
        assert!(sandbox().egress && !sandbox().read_only_root);
        assert_eq!(sandbox().capabilities, ["NET_BIND_SERVICE"]);

        for bad in [
            "sandbox:\n  capabilities: [SYS_ADMIN]\n",
            "sandbox:\n  capabilities: [ALL]\n",
            "sandbox:\n  pids_limit: 1\n",
            "sandbox:\n  networks: [\"a b\"]\n",
            "sandbox:\n  privileged: true\n",
        ] {
            let manifest = format!("{}{bad}", image_manifest());
            assert!(
                manager
                    .install(&package_zip_with_manifest(&manifest), values())
                    .await
                    .is_err(),
                "{bad}"
            );
        }
    }

    fn files_manifest() -> String {
        format!(
            "{}files:\n  - mount: /scripts\n    description: replay scripts\n    seed: scripts\n    max_bytes: 64\n",
            image_manifest()
        )
    }

    fn token_values(kind: &str) -> InstallValues {
        InstallValues {
            secrets: HashMap::from([("TOKEN".to_string(), "secret123".to_string())]),
            replace: true,
            source: Some(AppSource {
                kind: kind.into(),
                id: None,
                version: None,
            }),
            ..Default::default()
        }
    }

    // @lat: [[deploy#App files#Seeded at install]]
    #[tokio::test]
    async fn app_files_are_seeded_kept_on_upgrade_and_removed_on_uninstall() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);
        let package = package_zip_with_files(
            &files_manifest(),
            &[("scripts/compare.js", "v1"), ("scripts/lib/util.js", "u")],
        );
        manager
            .install(&package, token_values("package"))
            .await
            .unwrap();

        let svc = &load_catalog(&catalog_path).unwrap().services["test-image"];
        assert_eq!(svc.files[0].id(), "scripts");
        let folders = manager.list_files("test-image").unwrap();
        let paths: Vec<_> = folders[0].1.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["compare.js", "lib/util.js"]);

        // An admin's change is kept when the same app is upgraded.
        manager
            .put_file("test-image", "scripts", "compare.js", b"v2", "alice")
            .await
            .unwrap();
        manager
            .install(&package, token_values("package"))
            .await
            .unwrap();
        assert_eq!(
            manager
                .read_file("test-image", "scripts", "compare.js")
                .unwrap(),
            b"v2"
        );

        // Another app taking the name starts from its own seed.
        manager
            .install(&package, token_values("upload"))
            .await
            .unwrap();
        assert_eq!(
            manager
                .read_file("test-image", "scripts", "compare.js")
                .unwrap(),
            b"v1"
        );

        // Every change is recorded with who made it.
        let history = manager.file_history("test-image").unwrap();
        let put = history.iter().find(|r| r.action == "put").unwrap();
        assert_eq!(put.actor, "alice");
        assert_eq!(put.before.as_deref(), Some(files::sha256(b"v1").as_str()));
        assert_eq!(put.after.as_deref(), Some(files::sha256(b"v2").as_str()));
        assert!(history.iter().filter(|r| r.action == "seed").count() >= 4);

        manager.uninstall("test-image").await.unwrap();
        assert!(!temp_dir.path().join("files/test-image").exists());
    }

    // @lat: [[deploy#App data folders]]
    #[tokio::test]
    async fn data_folders_are_kept_on_upgrade_and_removed_on_uninstall() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);
        let manifest = format!(
            "{}data:\n  - mount: /root/.ollama\n    backup: false\n  - mount: /files\n",
            image_manifest()
        );
        let package = package_zip_with_manifest(&manifest);
        manager
            .install(&package, token_values("package"))
            .await
            .unwrap();
        let svc = &load_catalog(&catalog_path).unwrap().services["test-image"];
        assert_eq!(svc.data.len(), 2);
        assert!(!svc.data[0].backup && svc.data[1].backup);

        // What the app wrote (the driver creates the folders at start).
        let model = temp_dir.path().join("cache/test-image/root-.ollama/model");
        let note = temp_dir.path().join("data/test-image/files/note");
        for path in [&model, &note] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "x").unwrap();
        }
        // An upgrade of the same app keeps both.
        manager
            .install(&package, token_values("package"))
            .await
            .unwrap();
        assert!(model.exists() && note.exists());
        // Another app taking the name starts empty.
        manager
            .install(&package, token_values("upload"))
            .await
            .unwrap();
        assert!(!model.exists() && !note.exists());
        fs::create_dir_all(note.parent().unwrap()).unwrap();
        fs::write(&note, "x").unwrap();
        manager.uninstall("test-image").await.unwrap();
        assert!(!temp_dir.path().join("data/test-image").exists());

        // Mounts may not overlap each other or app files.
        let overlap = format!(
            "{}files:\n  - mount: /app\ndata:\n  - mount: /app/cache\n",
            image_manifest()
        );
        let err = manager
            .install(
                &package_zip_with_manifest(&overlap),
                token_values("package"),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("overlaps"), "{err}");
    }

    // @lat: [[deploy#App files#Changing a file]]
    #[tokio::test]
    async fn app_file_writes_are_checked() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);
        let package = package_zip_with_files(&files_manifest(), &[("scripts/a.js", "a")]);
        manager
            .install(&package, token_values("package"))
            .await
            .unwrap();

        let err = |r: Result<FileEntry, AppManagerError>| r.unwrap_err().to_string();
        assert!(
            err(manager
                .put_file("test-image", "scripts", "../x", b"", "a")
                .await)
            .contains("invalid file path")
        );
        assert!(
            err(manager
                .put_file("test-image", "scripts", "big", &[0; 65], "a")
                .await)
            .contains("limit is 64")
        );
        assert!(matches!(
            manager
                .put_file("test-image", "nope", "a.js", b"", "a")
                .await,
            Err(AppManagerError::NotFound(_))
        ));
        assert!(matches!(
            manager
                .put_file("missing", "scripts", "a.js", b"", "a")
                .await,
            Err(AppManagerError::NotFound(_))
        ));
        manager
            .delete_file("test-image", "scripts", "a.js", "a")
            .await
            .unwrap();
        assert!(matches!(
            manager.read_file("test-image", "scripts", "a.js"),
            Err(AppManagerError::NotFound(_))
        ));
    }

    // @lat: [[deploy#App files#Declaring files]]
    #[tokio::test]
    async fn app_files_declarations_are_validated() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);
        let refused = |manifest: String, files: &'static [(&'static str, &'static str)]| {
            let manager = &manager;
            async move {
                manager
                    .install(
                        &package_zip_with_files(&manifest, files),
                        token_values("package"),
                    )
                    .await
                    .unwrap_err()
                    .to_string()
            }
        };
        let with = |files: &str| format!("{}files:\n{files}", image_manifest());
        assert!(
            refused(with("  - mount: /proc/x\n"), &[])
                .await
                .contains("/proc")
        );
        assert!(
            refused(with("  - mount: scripts\n"), &[])
                .await
                .contains("absolute")
        );
        assert!(
            refused(with("  - mount: /a-b\n  - mount: /a/b\n"), &[])
                .await
                .contains("clashes")
        );
        assert!(
            refused(with("  - mount: /s\n    seed: missing\n"), &[])
                .await
                .contains("not a folder")
        );
        assert!(
            refused(
                with("  - mount: /s\n    seed: s\n    max_bytes: 2\n"),
                &[("s/a", "abc")]
            )
            .await
            .contains("limit is 2")
        );
        assert!(
            refused(with("  - mount: /s\n    readonly: false\n"), &[])
                .await
                .contains("unknown field")
        );
        let compose = "api_version: v1\nname: stack\napp:\n  type: compose\n  compose_file: compose.yaml\nplacement:\n  port: 80\nfiles:\n  - mount: /s\n";
        assert!(
            refused(compose.into(), &[("compose.yaml", "services: {}")])
                .await
                .contains("image apps")
        );
        assert!(!temp_dir.path().join("files").exists(), "nothing written");
    }

    #[tokio::test]
    async fn settings_follow_the_app_not_the_name() {
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);
        let package = package_zip_with_manifest(image_manifest());
        let values = |kind: &str, replace: bool| InstallValues {
            secrets: HashMap::from([("TOKEN".to_string(), "secret123".to_string())]),
            replace,
            source: Some(AppSource {
                kind: kind.into(),
                id: (kind == "library").then(|| "demo".into()),
                version: None,
            }),
            ..Default::default()
        };
        let service = || load_catalog(&catalog_path).unwrap().services["test-image"].clone();
        manager
            .install(&package, values("library", false))
            .await
            .unwrap();

        // Memory needs a new container; idle time does not.
        let memory = AppOverrides {
            memory: Some("256Mi".into()),
            ..Default::default()
        };
        assert!(manager.update_settings("test-image", memory).await.unwrap());
        let idle = AppOverrides {
            cooldown_seconds: Some(30),
            ..Default::default()
        };
        assert!(!manager.update_settings("test-image", idle).await.unwrap());
        // A PATCH to the policy is kept as a setting too.
        let patch: PolicyPatch =
            serde_json::from_str(r#"{"grant":{"operation":"read","role":"analyst"}}"#).unwrap();
        manager.update_policy("test-image", patch).await.unwrap();

        manager
            .install(&package, values("library", true))
            .await
            .unwrap();
        let upgraded = service();
        assert_eq!(upgraded.placement.cooldown_seconds, Some(30));
        assert_eq!(upgraded.permissions["read"], ["admin", "analyst"]);
        let memory_mb = |s: &ServiceConfig| {
            s.container
                .as_ref()
                .unwrap()
                .resources
                .as_ref()?
                .limits
                .memory
                .map(|q| q.0)
        };
        assert_eq!(memory_mb(&upgraded), Some(256));

        // Another app taking the name starts from its own manifest.
        manager
            .install(&package, values("package", true))
            .await
            .unwrap();
        let replaced = service();
        assert_eq!(replaced.overrides, None);
        assert_eq!(replaced.placement.cooldown_seconds, Some(60));
        assert_eq!(memory_mb(&replaced), None);
    }

    #[tokio::test]
    async fn policy_patch_grants_a_role_inside_one_org() {
        let manifest = r#"
api_version: v1
name: shared
app:
  type: image
  image: hello-world:latest
placement:
  port: 8080
tenant_permissions:
  org_client_alpha:
    read: [viewer]
  org_client_beta:
    read: [analyst]
"#;
        let temp_dir = tempfile::tempdir().unwrap();
        let catalog_path = temp_dir.path().join("services.json");
        let manager = AppManager::new(&catalog_path);
        manager
            .install(
                &package_zip_with_manifest(manifest),
                InstallValues::default(),
            )
            .await
            .unwrap();

        manager
            .update_policy(
                "shared",
                PolicyPatch {
                    grant: Some(PolicyGrant {
                        org: Some("org_client_alpha".into()),
                        operation: "add".into(),
                        role: "analyst".into(),
                    }),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let svc = manager.get_service("shared").unwrap();
        let alpha = svc
            .tenant_permissions
            .as_ref()
            .unwrap()
            .get("org_client_alpha")
            .unwrap();
        assert_eq!(alpha.get("add").unwrap(), &vec!["analyst".to_string()]);
        assert!(
            svc.tenant_permissions
                .as_ref()
                .unwrap()
                .get("org_client_beta")
                .unwrap()
                .get("add")
                .is_none()
        );
    }
}
