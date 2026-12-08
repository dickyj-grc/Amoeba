//! Install any MCP server by name: an MCP Registry server name
//! (`io.github.owner/server`), an npm package (`npm:<pkg>` or a bare npm
//! name) or a PyPI package (`pypi:<pkg>`) becomes a generated `amoeba.yaml`,
//! like the hand-written stdio apps in the library: the server runs inside
//! the app sandbox behind Supergateway, which serves its stdio over
//! streamable HTTP, and it scales to zero when idle.
//!
//! Every install is pinned: "latest" (or a dist-tag) is resolved to the
//! concrete version npm or PyPI reports, so reinstalling gives the same code.
//! The fetches go only to the three configured base URLs
//! ([`PackageSources`]); names and versions are checked before they reach a
//! URL or the start command, and every word of the command is shell-quoted.

use crate::apps::library::LibraryField;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_yaml::{Mapping, Value as Yaml};
use std::collections::BTreeMap;
use std::io::Write;
use std::time::Duration;

pub const DEFAULT_MCP_REGISTRY: &str = "https://registry.modelcontextprotocol.io";
pub const DEFAULT_NPM_REGISTRY: &str = "https://registry.npmjs.org";
pub const DEFAULT_PYPI: &str = "https://pypi.org";

/// Images that bridge a stdio server to streamable HTTP, as the library's
/// fetch and filesystem apps do.
const NODE_BRIDGE_IMAGE: &str = "supercorp/supergateway:latest";
const UVX_BRIDGE_IMAGE: &str = "supercorp/supergateway:uvx";
const BRIDGE_PORT: u16 = 3001;
const COOLDOWN_SECONDS: u64 = 300;
/// Largest registry, npm or PyPI answer read.
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

// @lat: [[install-by-name#Sources]]
/// Where names are looked up. Each defaults to the public service and can be
/// set with `AMOEBA_MCP_REGISTRY_URL`, `AMOEBA_NPM_REGISTRY_URL` and
/// `AMOEBA_PYPI_URL` (a mirror, or a mock in tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageSources {
    pub mcp_registry: String,
    pub npm: String,
    pub pypi: String,
}

impl Default for PackageSources {
    fn default() -> Self {
        PackageSources {
            mcp_registry: DEFAULT_MCP_REGISTRY.into(),
            npm: DEFAULT_NPM_REGISTRY.into(),
            pypi: DEFAULT_PYPI.into(),
        }
    }
}

impl PackageSources {
    pub fn from_env() -> Self {
        let get = |key: &str, default: &str| {
            std::env::var(key)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| default.to_string())
        };
        PackageSources {
            mcp_registry: get("AMOEBA_MCP_REGISTRY_URL", DEFAULT_MCP_REGISTRY),
            npm: get("AMOEBA_NPM_REGISTRY_URL", DEFAULT_NPM_REGISTRY),
            pypi: get("AMOEBA_PYPI_URL", DEFAULT_PYPI),
        }
    }

    /// Same base URLs for every source, e.g. one mock server in a test.
    pub fn all_at(base: &str) -> Self {
        PackageSources {
            mcp_registry: base.into(),
            npm: base.into(),
            pypi: base.into(),
        }
    }
}

/// What the installer typed, parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameQuery {
    Registry {
        name: String,
        version: Option<String>,
    },
    Npm {
        package: String,
        version: Option<String>,
    },
    Pypi {
        package: String,
        version: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// The name or version is malformed.
    BadRequest(String),
    NotFound(String),
    /// Found, but not something Amoeba can run (e.g. only a hosted remote).
    Unsupported(String),
    /// The registry, npm or PyPI could not be reached or answered badly.
    Upstream(String),
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResolveError::BadRequest(m)
            | ResolveError::NotFound(m)
            | ResolveError::Unsupported(m)
            | ResolveError::Upstream(m) => f.write_str(m),
        }
    }
}

// @lat: [[install-by-name#Names]]
/// Parses `io.github.owner/server[@version]`, `npm:<pkg>[@version]`,
/// `pypi:<pkg>[==version]` or a bare npm name.
pub fn parse_query(input: &str) -> Result<NameQuery, ResolveError> {
    let input = input.trim();
    let bad = |m: String| Err(ResolveError::BadRequest(m));
    if input.is_empty() {
        return bad("type an MCP Registry server name, an npm package or a PyPI package".into());
    }
    if let Some(rest) = input.strip_prefix("npm:") {
        let (package, version) = split_npm(rest.trim());
        return npm_query(package, version);
    }
    if let Some(rest) = input.strip_prefix("pypi:") {
        let rest = rest.trim();
        let (package, version) = match rest.split_once("==").or_else(|| rest.split_once('@')) {
            Some((p, v)) => (p.trim(), Some(v.trim())),
            None => (rest, None),
        };
        if !is_pypi_name(package) {
            return bad(format!("{package:?} is not a valid PyPI package name"));
        }
        let version = check_version(version)?;
        return Ok(NameQuery::Pypi {
            package: package.to_string(),
            version,
        });
    }
    // A registry name has a reverse-DNS namespace: `io.github.owner/server`.
    if !input.starts_with('@')
        && let Some((namespace, _)) = input.split_once('/')
        && namespace.contains('.')
    {
        let (name, version) = match input.rsplit_once('@') {
            Some((n, v)) => (n, Some(v)),
            None => (input, None),
        };
        if !is_registry_name(name) {
            return bad(format!(
                "{name:?} is not a valid MCP Registry server name (like io.github.owner/server)"
            ));
        }
        let version = check_version(version)?;
        return Ok(NameQuery::Registry {
            name: name.to_string(),
            version,
        });
    }
    let (package, version) = split_npm(input);
    npm_query(package, version)
}

/// `@scope/pkg@1.2.3` → (`@scope/pkg`, `1.2.3`); the scope's `@` is not a
/// version separator.
fn split_npm(text: &str) -> (&str, Option<&str>) {
    match text.rfind('@') {
        Some(at) if at > 0 => (&text[..at], Some(&text[at + 1..])),
        _ => (text, None),
    }
}

fn npm_query(package: &str, version: Option<&str>) -> Result<NameQuery, ResolveError> {
    if !is_npm_name(package) {
        return Err(ResolveError::BadRequest(format!(
            "{package:?} is not an npm package name; use npm:<package>, pypi:<package> or an MCP Registry name like io.github.owner/server"
        )));
    }
    Ok(NameQuery::Npm {
        package: package.to_string(),
        version: check_version(version)?,
    })
}

fn check_version(version: Option<&str>) -> Result<Option<String>, ResolveError> {
    match version.map(str::trim) {
        None | Some("") => Ok(None),
        Some(v) if is_version_text(v) => Ok(Some(v.to_string())),
        Some(v) => Err(ResolveError::BadRequest(format!("{v:?} is not a version"))),
    }
}

/// A version or tag: letters, digits and `. + - _ !`, starting with a letter
/// or digit. Nothing that could leave a URL path segment or a shell word.
fn is_version_text(v: &str) -> bool {
    v.len() <= 64
        && v.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-' | '_' | '!'))
}

/// `1.2.3`, `1.2.3-beta.1`, `2024.10.1`, `0.6`: what a pin must look like (not
/// a tag such as `latest`).
fn is_exact_version(v: &str) -> bool {
    is_version_text(v)
        && v.chars().next().is_some_and(|c| c.is_ascii_digit())
        && v.contains('.')
        && v != "latest"
}

fn is_npm_name(name: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && p.chars()
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && p.chars().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.' | '_' | '~')
            })
    };
    if name.len() > 214 {
        return false;
    }
    match name.strip_prefix('@') {
        Some(scoped) => scoped
            .split_once('/')
            .is_some_and(|(scope, pkg)| part(scope) && part(pkg)),
        None => part(name),
    }
}

fn is_pypi_name(name: &str) -> bool {
    name.len() <= 128
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
}

fn is_registry_name(name: &str) -> bool {
    let Some((namespace, server)) = name.split_once('/') else {
        return false;
    };
    let ok = |s: &str| {
        !s.is_empty()
            && s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
    };
    name.len() <= 200 && ok(namespace) && namespace.contains('.') && ok(server)
}

/// A generated app, ready to preview or install.
#[derive(Debug, Clone, Serialize)]
pub struct Resolved {
    /// `registry`, `npm` or `pypi`: where the name was found.
    pub source: String,
    /// The name with its pinned version, e.g. `npm:@scope/pkg@1.2.3`; the
    /// console installs this so the install matches the preview.
    pub pinned_query: String,
    /// The MCP Registry server name, when found there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registry_name: Option<String>,
    /// `npm`, `pypi` or `oci`: what runs.
    pub package_type: String,
    pub package: String,
    /// The exact version installed.
    pub version: String,
    /// The service name, unless the installer picks another.
    pub name: String,
    pub description: String,
    /// The generated `amoeba.yaml`.
    pub manifest: String,
    /// Settings and secrets the installer fills in, as in the library.
    pub env: BTreeMap<String, LibraryField>,
    pub secrets: BTreeMap<String, LibraryField>,
    /// What the installer should know, e.g. a skipped variable.
    pub warnings: Vec<String>,
}

impl Resolved {
    /// The source recorded on the installed service.
    pub fn app_source(&self) -> crate::config::schema::AppSource {
        crate::config::schema::AppSource {
            kind: self.source.clone(),
            id: Some(
                self.registry_name
                    .clone()
                    .unwrap_or_else(|| self.package.clone()),
            ),
            version: Some(self.version.clone()),
        }
    }

    /// The manifest as a package zip for `AppManager::install`.
    pub fn package_zip(&self) -> Result<Vec<u8>, String> {
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let options: zip::write::FileOptions<()> = zip::write::FileOptions::default();
            zip.start_file("amoeba.yaml", options)
                .map_err(|e| e.to_string())?;
            zip.write_all(self.manifest.as_bytes())
                .map_err(|e| e.to_string())?;
            zip.finish().map_err(|e| e.to_string())?;
        }
        Ok(buf)
    }
}

/// How the server is launched.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Runner {
    /// `npx` behind Supergateway.
    Npx,
    /// `uvx` behind Supergateway.
    Uvx,
    /// A published image that serves MCP over HTTP itself.
    OciHttp { port: u16, path: String },
}

/// A word of the start command: a literal, or an env var the installer sets.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Word {
    Lit(String),
    Env(String),
}

/// One setting or secret the server reads.
#[derive(Debug, Clone, Default)]
struct Variable {
    name: String,
    description: String,
    required: bool,
    secret: bool,
    default: Option<String>,
    choices: Option<Vec<String>>,
}

/// Everything needed to write the manifest.
#[derive(Debug, Clone)]
struct Launch {
    source: &'static str,
    registry_name: Option<String>,
    /// The registry entry's own version, so the console's install looks up
    /// the entry the preview showed.
    registry_version: Option<String>,
    runner: Runner,
    /// npm or PyPI package, or the image for OCI.
    package: String,
    version: String,
    description: String,
    docs: Option<String>,
    runtime_args: Vec<Word>,
    package_args: Vec<Word>,
    variables: Vec<Variable>,
    warnings: Vec<String>,
}

// @lat: [[install-by-name#Resolution]]
/// Looks the name up and generates its manifest. `name` replaces the
/// derived service name.
pub async fn resolve(
    sources: &PackageSources,
    query: &NameQuery,
    name: Option<&str>,
) -> Result<Resolved, ResolveError> {
    let client = http_client()?;
    let launch = match query {
        NameQuery::Npm { package, version } => {
            let (version, description) =
                npm_version(&client, &sources.npm, package, version.as_deref()).await?;
            Launch {
                source: "npm",
                registry_name: None,
                registry_version: None,
                runner: Runner::Npx,
                docs: Some(format!("https://www.npmjs.com/package/{package}")),
                package: package.clone(),
                version,
                description,
                runtime_args: Vec::new(),
                package_args: Vec::new(),
                variables: Vec::new(),
                warnings: Vec::new(),
            }
        }
        NameQuery::Pypi { package, version } => {
            let (version, description) =
                pypi_version(&client, &sources.pypi, package, version.as_deref()).await?;
            Launch {
                source: "pypi",
                registry_name: None,
                registry_version: None,
                runner: Runner::Uvx,
                docs: Some(format!("https://pypi.org/project/{package}/")),
                package: package.clone(),
                version,
                description,
                runtime_args: Vec::new(),
                package_args: Vec::new(),
                variables: Vec::new(),
                warnings: Vec::new(),
            }
        }
        NameQuery::Registry { name, version } => {
            registry_launch(&client, sources, name, version.as_deref()).await?
        }
    };
    let service = match name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => {
            crate::apps::build::validate_image_name(n).map_err(ResolveError::BadRequest)?;
            n.to_string()
        }
        None => service_name_for(launch.registry_name.as_deref().unwrap_or(&launch.package)),
    };
    generate(launch, &service)
}

fn http_client() -> Result<reqwest::Client, ResolveError> {
    // Follow redirects only on the same host (PyPI redirects a name to its
    // normalized form), so a registry answer cannot send the gateway
    // elsewhere.
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        let same_host = attempt
            .previous()
            .first()
            .is_some_and(|first| first.host_str() == attempt.url().host_str());
        if same_host && attempt.previous().len() < 5 {
            attempt.follow()
        } else {
            attempt.stop()
        }
    });
    reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .redirect(policy)
        .user_agent(concat!("amoeba/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| ResolveError::Upstream(e.to_string()))
}

/// GETs JSON; `None` on 404.
async fn fetch_json(
    client: &reqwest::Client,
    url: reqwest::Url,
    what: &str,
) -> Result<Option<Value>, ResolveError> {
    let upstream = |e: String| ResolveError::Upstream(format!("{what}: {e}"));
    let mut resp = client
        .get(url)
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|e| upstream(e.without_url().to_string()))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !resp.status().is_success() {
        return Err(upstream(format!("answered {}", resp.status())));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| upstream(e.without_url().to_string()))?
    {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_BODY_BYTES {
            return Err(upstream("answer is too large".into()));
        }
    }
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|e| upstream(format!("not JSON: {e}")))
}

fn join_url(base: &str, path: &str) -> Result<reqwest::Url, ResolveError> {
    reqwest::Url::parse(&format!("{}{path}", base.trim_end_matches('/')))
        .map_err(|e| ResolveError::Upstream(format!("bad base URL {base:?}: {e}")))
}

/// The exact version of an npm package (`latest` when none is asked), and its
/// description.
async fn npm_version(
    client: &reqwest::Client,
    base: &str,
    package: &str,
    version: Option<&str>,
) -> Result<(String, String), ResolveError> {
    let wanted = version.unwrap_or("latest");
    // `/<pkg>/<version or dist-tag>` answers one version's manifest.
    let url = join_url(base, &format!("/{package}/{wanted}"))?;
    let doc = fetch_json(client, url, "npm")
        .await?
        .ok_or_else(|| ResolveError::NotFound(format!("npm has no {package}@{wanted}")))?;
    let pinned = doc
        .get("version")
        .and_then(Value::as_str)
        .filter(|v| is_exact_version(v))
        .ok_or_else(|| {
            ResolveError::Upstream(format!("npm gave no exact version for {package}@{wanted}"))
        })?;
    Ok((pinned.to_string(), text(&doc, "description")))
}

/// The exact version of a PyPI package (the latest release when none is
/// asked), and its summary.
async fn pypi_version(
    client: &reqwest::Client,
    base: &str,
    package: &str,
    version: Option<&str>,
) -> Result<(String, String), ResolveError> {
    let path = match version {
        Some(v) => format!("/pypi/{package}/{v}/json"),
        None => format!("/pypi/{package}/json"),
    };
    let doc = fetch_json(client, join_url(base, &path)?, "PyPI")
        .await?
        .ok_or_else(|| {
            ResolveError::NotFound(match version {
                Some(v) => format!("PyPI has no {package}=={v}"),
                None => format!("PyPI has no package {package}"),
            })
        })?;
    let info = doc.get("info").cloned().unwrap_or(Value::Null);
    let pinned = info
        .get("version")
        .and_then(Value::as_str)
        .filter(|v| is_exact_version(v))
        .ok_or_else(|| {
            ResolveError::Upstream(format!("PyPI gave no exact version for {package}"))
        })?;
    Ok((pinned.to_string(), text(&info, "summary")))
}

fn text(doc: &Value, key: &str) -> String {
    doc.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// A package entry of a registry `server.json`. Field names are the
/// current camelCase ones; the snake_case aliases are the older schema's.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct RegistryPackage {
    #[serde(
        rename = "registryType",
        alias = "registry_type",
        alias = "registry_name"
    )]
    registry_type: String,
    #[serde(rename = "registryBaseUrl", alias = "registry_base_url")]
    registry_base_url: Option<String>,
    #[serde(alias = "name")]
    identifier: String,
    version: Option<String>,
    transport: Option<RegistryTransport>,
    #[serde(rename = "runtimeArguments", alias = "runtime_arguments")]
    runtime_arguments: Vec<RegistryArgument>,
    #[serde(rename = "packageArguments", alias = "package_arguments")]
    package_arguments: Vec<RegistryArgument>,
    #[serde(rename = "environmentVariables", alias = "environment_variables")]
    environment_variables: Vec<RegistryInput>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct RegistryTransport {
    r#type: String,
    url: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct RegistryArgument {
    /// `positional` or `named`.
    r#type: String,
    name: Option<String>,
    value: Option<String>,
    default: Option<String>,
    #[serde(rename = "valueHint", alias = "value_hint")]
    value_hint: Option<String>,
    description: String,
    #[serde(rename = "isRequired", alias = "is_required")]
    is_required: bool,
    #[serde(rename = "isSecret", alias = "is_secret")]
    is_secret: bool,
    choices: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct RegistryInput {
    name: String,
    description: String,
    #[serde(rename = "isRequired", alias = "is_required")]
    is_required: bool,
    #[serde(rename = "isSecret", alias = "is_secret")]
    is_secret: bool,
    default: Option<String>,
    choices: Option<Vec<String>>,
}

/// Finds the server in the MCP Registry and picks a package it can run:
/// npm, then PyPI, then an OCI image that serves HTTP.
async fn registry_launch(
    client: &reqwest::Client,
    sources: &PackageSources,
    name: &str,
    version: Option<&str>,
) -> Result<Launch, ResolveError> {
    let mut url = join_url(&sources.mcp_registry, "/v0/servers")?;
    url.query_pairs_mut()
        .append_pair("search", name)
        .append_pair("version", version.unwrap_or("latest"));
    let doc = fetch_json(client, url, "MCP Registry")
        .await?
        .unwrap_or(Value::Null);
    let server = doc
        .get("servers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        // Entries are `{server, _meta}`; older answers were the server itself.
        .map(|entry| entry.get("server").unwrap_or(entry))
        .filter(|s| s.get("name").and_then(Value::as_str) == Some(name))
        .find(|s| version.is_none_or(|v| s.get("version").and_then(Value::as_str) == Some(v)))
        .cloned()
        .ok_or_else(|| {
            ResolveError::NotFound(match version {
                Some(v) => format!("the MCP Registry has no {name} version {v}"),
                None => format!("the MCP Registry has no server named {name}"),
            })
        })?;

    let packages: Vec<RegistryPackage> = server
        .get("packages")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ResolveError::Upstream(format!("MCP Registry: bad packages: {e}")))?
        .unwrap_or_default();
    let pick = |kind: &str| {
        packages
            .iter()
            .find(|p| p.registry_type.eq_ignore_ascii_case(kind))
    };
    let oci_http = packages.iter().find(|p| {
        p.registry_type.eq_ignore_ascii_case("oci")
            && p.transport
                .as_ref()
                .is_some_and(|t| t.r#type != "stdio" && t.r#type != "sse")
    });
    let Some(package) = pick("npm").or_else(|| pick("pypi")).or(oci_http) else {
        let remotes: Vec<String> = server
            .get("remotes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|r| r.get("url").and_then(Value::as_str).map(String::from))
            .collect();
        let kinds: Vec<&str> = packages.iter().map(|p| p.registry_type.as_str()).collect();
        return Err(ResolveError::Unsupported(
            if !remotes.is_empty() && packages.is_empty() {
                format!(
                    "{name} is a hosted remote server ({}), not a package Amoeba can run",
                    remotes.join(", ")
                )
            } else {
                format!(
                    "{name} has no npm, PyPI or HTTP image package Amoeba can run (packages: {})",
                    if kinds.is_empty() {
                        "none".into()
                    } else {
                        kinds.join(", ")
                    }
                )
            },
        ));
    };

    let description = text(&server, "description");
    let docs = server
        .get("repository")
        .and_then(|r| r.get("url"))
        .or_else(|| server.get("websiteUrl"))
        .and_then(Value::as_str)
        .filter(|u| u.starts_with("https://"))
        .map(String::from);
    let mut warnings = Vec::new();
    let mut variables = Vec::new();
    for input in &package.environment_variables {
        variables.push(Variable {
            name: input.name.clone(),
            description: input.description.clone(),
            required: input.is_required,
            secret: input.is_secret,
            default: input.default.clone(),
            choices: input.choices.clone(),
        });
    }
    let runtime_args = argument_words(&package.runtime_arguments, &mut variables, &mut warnings)?;
    let package_args = argument_words(&package.package_arguments, &mut variables, &mut warnings)?;
    let registry_version = package
        .version
        .clone()
        .filter(|v| is_version_text(v) && v != "latest");

    let kind = package.registry_type.to_ascii_lowercase();
    let (runner, package_name, version) = match kind.as_str() {
        "npm" | "pypi" => {
            let default_base = if kind == "npm" {
                DEFAULT_NPM_REGISTRY
            } else {
                DEFAULT_PYPI
            };
            if let Some(base) = &package.registry_base_url
                && base.trim_end_matches('/') != default_base
            {
                return Err(ResolveError::Unsupported(format!(
                    "{name} installs from {base}; only the public npm and PyPI registries (or the configured mirror) are used"
                )));
            }
            let ok = if kind == "npm" {
                is_npm_name(&package.identifier)
            } else {
                is_pypi_name(&package.identifier)
            };
            if !ok {
                return Err(ResolveError::Upstream(format!(
                    "MCP Registry: {:?} is not a valid {kind} package name",
                    package.identifier
                )));
            }
            // Pin through npm or PyPI itself: confirms the version exists and
            // turns a missing or "latest" one into an exact version.
            let (version, _) = if kind == "npm" {
                npm_version(
                    client,
                    &sources.npm,
                    &package.identifier,
                    registry_version.as_deref(),
                )
                .await?
            } else {
                pypi_version(
                    client,
                    &sources.pypi,
                    &package.identifier,
                    registry_version.as_deref(),
                )
                .await?
            };
            let runner = if kind == "npm" {
                Runner::Npx
            } else {
                Runner::Uvx
            };
            (runner, package.identifier.clone(), version)
        }
        _ => {
            let (image, version) = oci_image(&package.identifier, registry_version.as_deref())?;
            let url = package.transport.as_ref().and_then(|t| t.url.clone());
            let (port, path) = http_target(url.as_deref());
            (Runner::OciHttp { port, path }, image, version)
        }
    };
    Ok(Launch {
        source: "registry",
        registry_name: Some(name.to_string()),
        registry_version: server
            .get("version")
            .and_then(Value::as_str)
            .filter(|v| is_version_text(v))
            .map(String::from),
        runner,
        package: package_name,
        version,
        description,
        docs,
        runtime_args,
        package_args,
        variables,
        warnings,
    })
}

/// `ghcr.io/o/img` + `1.2.0` → (`ghcr.io/o/img:1.2.0`, `1.2.0`). An image
/// that already carries a tag or digest keeps it; `latest` is refused.
fn oci_image(identifier: &str, version: Option<&str>) -> Result<(String, String), ResolveError> {
    let valid = !identifier.is_empty()
        && identifier.len() <= 255
        && identifier.chars().all(|c| {
            c.is_ascii_lowercase()
                || c.is_ascii_digit()
                || matches!(c, '.' | '/' | '-' | '_' | ':' | '@')
        });
    if !valid {
        return Err(ResolveError::Upstream(format!(
            "MCP Registry: {identifier:?} is not an image name"
        )));
    }
    let last = identifier.rsplit('/').next().unwrap_or(identifier);
    let (image, version) = if let Some((_, digest)) = identifier.split_once('@') {
        (identifier.to_string(), digest.to_string())
    } else if let Some((_, tag)) = last.split_once(':') {
        (identifier.to_string(), tag.to_string())
    } else if let Some(v) = version {
        (format!("{identifier}:{v}"), v.to_string())
    } else {
        (identifier.to_string(), String::new())
    };
    if version.is_empty() || version == "latest" {
        return Err(ResolveError::Unsupported(format!(
            "image {identifier} has no pinned version in the MCP Registry"
        )));
    }
    Ok((image, version))
}

/// Port and path of an HTTP transport URL such as
/// `http://localhost:8080/mcp`; `{port}`-style templates fall back to 8080.
fn http_target(url: Option<&str>) -> (u16, String) {
    let parsed = url.and_then(|u| url::Url::parse(u).ok());
    let port = parsed
        .as_ref()
        .and_then(|u| u.port())
        .filter(|p| *p != 0)
        .unwrap_or(8080);
    let path = parsed
        .as_ref()
        .map(|u| u.path().to_string())
        .filter(|p| p.starts_with('/') && p.len() > 1 && !p.contains('{'))
        .unwrap_or_else(|| "/mcp".into());
    (port, path)
}

/// Turns registry arguments into command words. A required argument with no
/// value becomes an env var the installer fills in.
fn argument_words(
    args: &[RegistryArgument],
    variables: &mut Vec<Variable>,
    warnings: &mut Vec<String>,
) -> Result<Vec<Word>, ResolveError> {
    let mut words = Vec::new();
    for arg in args {
        // `{name}` templates refer to registry variables Amoeba does not
        // model; treat them as unset.
        let value = arg
            .value
            .clone()
            .or_else(|| arg.default.clone())
            .filter(|v| !v.contains('{'));
        let named = arg.r#type == "named";
        let label = arg
            .name
            .clone()
            .or_else(|| arg.value_hint.clone())
            .unwrap_or_else(|| "argument".into());
        if named {
            let flag = arg.name.clone().unwrap_or_default();
            if flag.is_empty() || !flag.starts_with('-') {
                warnings.push(format!("skipped a named argument without a flag: {label}"));
                continue;
            }
            match value {
                Some(v) => words.extend([Word::Lit(flag), Word::Lit(v)]),
                None if arg.is_required => {
                    let var = arg_variable(arg, &flag, variables);
                    words.extend([Word::Lit(flag), Word::Env(var)]);
                }
                None => {}
            }
        } else {
            match value {
                Some(v) => words.push(Word::Lit(v)),
                None if arg.is_required => {
                    let var = arg_variable(arg, &label, variables);
                    words.push(Word::Env(var));
                }
                None => warnings.push(format!(
                    "optional argument {label} is not passed; set it by editing the app's command"
                )),
            }
        }
    }
    for w in &words {
        if let Word::Lit(v) = w
            && v.contains("${")
        {
            return Err(ResolveError::Unsupported(format!(
                "argument {v:?} uses ${{...}}, which a manifest command cannot hold"
            )));
        }
    }
    Ok(words)
}

/// Declares the env var that carries a required argument's value.
fn arg_variable(arg: &RegistryArgument, label: &str, variables: &mut Vec<Variable>) -> String {
    let base = arg.value_hint.as_deref().unwrap_or(label);
    let mut name: String = base
        .trim_start_matches('-')
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        name = format!("ARG_{name}");
    }
    let name = format!("MCP_ARG_{name}");
    if !variables.iter().any(|v| v.name == name) {
        variables.push(Variable {
            name: name.clone(),
            description: if arg.description.is_empty() {
                format!("Value of the server's {label} argument.")
            } else {
                arg.description.clone()
            },
            required: true,
            secret: arg.is_secret,
            default: None,
            choices: arg.choices.clone(),
        });
    }
    name
}

/// A service name from a package or server name: its last part, lowercase.
fn service_name_for(name: &str) -> String {
    let last = name.rsplit('/').next().unwrap_or(name);
    let mut out = String::new();
    for c in last.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out: String = out.trim_end_matches('-').chars().take(63).collect();
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() {
        "mcp-server".into()
    } else {
        out
    }
}

/// One shell word, quoted unless it is plainly safe.
fn sh_quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "@%+=:,./_-".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

fn shell_words(words: &[Word]) -> Vec<String> {
    words
        .iter()
        .map(|w| match w {
            Word::Lit(v) => sh_quote(v),
            // `$NAME`, not `${NAME}`: the manifest refuses `${...}` other than
            // `${PORT}`. Supergateway runs the command with a shell, which
            // expands it from the container's env.
            Word::Env(name) => format!("\"${name}\""),
        })
        .collect()
}

fn is_env_name(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= 128
}

fn y(s: &str) -> Yaml {
    Yaml::String(s.to_string())
}

fn map(pairs: Vec<(&str, Yaml)>) -> Yaml {
    let mut m = Mapping::new();
    for (k, v) in pairs {
        m.insert(y(k), v);
    }
    Yaml::Mapping(m)
}

fn seq(items: &[&str]) -> Yaml {
    Yaml::Sequence(items.iter().map(|s| y(s)).collect())
}

fn short(text: &str, max: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= max {
        text
    } else {
        let cut: String = text.chars().take(max - 1).collect();
        format!("{}…", cut.trim_end())
    }
}

// @lat: [[install-by-name#Generated manifest]]
/// Writes the manifest, mirroring the library's stdio apps.
fn generate(launch: Launch, service: &str) -> Result<Resolved, ResolveError> {
    let mut warnings = launch.warnings.clone();
    let origin = match launch.runner {
        Runner::Npx => format!("npm {}@{}", launch.package, launch.version),
        Runner::Uvx => format!("PyPI {}=={}", launch.package, launch.version),
        Runner::OciHttp { .. } => format!("image {}", launch.package),
    };
    let what = if launch.description.is_empty() {
        format!(
            "MCP server {}",
            launch.registry_name.as_deref().unwrap_or(&launch.package)
        )
    } else {
        short(&launch.description, 240)
    };
    let description = match launch.runner {
        Runner::OciHttp { .. } => format!("{what} (installed by name: {origin})"),
        _ => format!("{what} (installed by name: {origin}, served over HTTP by Supergateway)"),
    };

    // Settings and secrets: the bridge's own first, then the server's.
    let mut env: BTreeMap<String, (Yaml, LibraryField)> = BTreeMap::new();
    let mut secrets: BTreeMap<String, (Yaml, LibraryField)> = BTreeMap::new();
    let mut fixed = |key: &str, description: &str, value: &str| {
        let field = map(vec![("description", y(description)), ("default", y(value))]);
        env.insert(
            key.to_string(),
            (
                field,
                LibraryField {
                    description: description.into(),
                    required: false,
                    default: Some(value.into()),
                    r#type: Some("string".into()),
                    options: None,
                },
            ),
        );
    };
    if launch.runner == Runner::Npx {
        fixed(
            "HOME",
            "Home for node's files. Keep /tmp: the rest of the filesystem is read-only.",
            "/tmp",
        );
        fixed(
            "NPM_CONFIG_CACHE",
            "Where npx keeps the downloaded server, in the /cache data folder.",
            "/cache/npm",
        );
    }
    let reserved = ["PORT", "HOME", "NPM_CONFIG_CACHE"];
    for var in &launch.variables {
        if !is_env_name(&var.name) {
            warnings.push(format!(
                "skipped variable {:?}: not a valid env name",
                var.name
            ));
            continue;
        }
        if reserved.contains(&var.name.as_str())
            || env.contains_key(&var.name)
            || secrets.contains_key(&var.name)
        {
            warnings.push(format!("skipped variable {}: Amoeba sets it", var.name));
            continue;
        }
        let description = if var.description.is_empty() {
            format!("{} for the server.", var.name)
        } else {
            short(&var.description, 300)
        };
        if var.secret {
            let mut pairs = vec![("description", y(&description))];
            pairs.push(("required", Yaml::Bool(var.required)));
            secrets.insert(
                var.name.clone(),
                (
                    map(pairs),
                    LibraryField {
                        description,
                        required: var.required,
                        default: None,
                        r#type: None,
                        options: None,
                    },
                ),
            );
        } else {
            let mut pairs = vec![("description", y(&description))];
            if var.required {
                pairs.push(("required", Yaml::Bool(true)));
            }
            if let Some(d) = &var.default {
                pairs.push(("default", y(d)));
            }
            let options = var.choices.clone().filter(|c| !c.is_empty());
            if let Some(o) = &options {
                pairs.push(("options", Yaml::Sequence(o.iter().map(|s| y(s)).collect())));
            }
            env.insert(
                var.name.clone(),
                (
                    map(pairs),
                    LibraryField {
                        description,
                        required: var.required && var.default.is_none(),
                        default: var.default.clone(),
                        r#type: Some("string".into()),
                        options,
                    },
                ),
            );
        }
    }

    let token_role = format!("mcp:{service}");
    let (image, command, port, path) = match &launch.runner {
        Runner::Npx | Runner::Uvx => {
            let (runtime, spec, image) = if launch.runner == Runner::Npx {
                (
                    vec!["npx".to_string(), "--yes".to_string()],
                    format!("{}@{}", launch.package, launch.version),
                    NODE_BRIDGE_IMAGE,
                )
            } else {
                (
                    vec!["uvx".to_string()],
                    format!("{}=={}", launch.package, launch.version),
                    UVX_BRIDGE_IMAGE,
                )
            };
            let mut stdio = runtime;
            stdio.extend(shell_words(&launch.runtime_args));
            stdio.push(sh_quote(&spec));
            stdio.extend(shell_words(&launch.package_args));
            let command = vec![
                "--stdio".to_string(),
                stdio.join(" "),
                "--outputTransport".into(),
                "streamableHttp".into(),
                "--port".into(),
                "${PORT}".into(),
                "--stateful".into(),
                // Each MCP session runs its own server process; idle ones end
                // after 5 minutes.
                "--sessionTimeout".into(),
                "300000".into(),
            ];
            (image.to_string(), command, BRIDGE_PORT, "/mcp".to_string())
        }
        Runner::OciHttp { port, path } => {
            // An image app's command replaces its CMD; only the package
            // arguments belong there.
            let mut command: Vec<String> = Vec::new();
            for w in &launch.package_args {
                match w {
                    Word::Lit(v) => command.push(v.clone()),
                    Word::Env(name) => {
                        return Err(ResolveError::Unsupported(format!(
                            "image {} needs a value for {name} in its command, which an image app cannot take from a setting",
                            launch.package
                        )));
                    }
                }
            }
            if !launch.runtime_args.is_empty() {
                warnings.push(
                    "the image's runtime arguments (docker run flags) are not applied".into(),
                );
            }
            (launch.package.clone(), command, *port, path.clone())
        }
    };

    let mut app = vec![("type", y("image")), ("image", y(&image))];
    if !command.is_empty() {
        app.push((
            "command",
            Yaml::Sequence(command.iter().map(|s| y(s)).collect()),
        ));
    }
    let schema_map = |fields: &BTreeMap<String, (Yaml, LibraryField)>| {
        let mut m = Mapping::new();
        for (k, (v, _)) in fields {
            m.insert(y(k), v.clone());
        }
        Yaml::Mapping(m)
    };
    let mut schema = Vec::new();
    if !env.is_empty() {
        schema.push(("env", schema_map(&env)));
    }
    if !secrets.is_empty() {
        schema.push(("secrets", schema_map(&secrets)));
    }

    let mut doc: Vec<(&str, Yaml)> = vec![
        ("api_version", y("v1")),
        ("name", y(service)),
        ("version", y(&launch.version)),
        ("description", y(&description)),
        ("author", y(&format!("Amoeba install by name ({origin})"))),
        ("app", map(app)),
        (
            "placement",
            map(vec![
                ("port", Yaml::Number(port.into())),
                ("cooldown_seconds", Yaml::Number(COOLDOWN_SECONDS.into())),
            ]),
        ),
        ("local_upstream", Yaml::Bool(true)),
        (
            "permissions",
            map(vec![
                ("read", seq(&["admin", &token_role])),
                ("add", seq(&["admin", &token_role])),
                ("delete", seq(&["admin", &token_role])),
            ]),
        ),
    ];
    if !schema.is_empty() {
        doc.push(("schema", map(schema)));
    }
    let sandbox = match launch.runner {
        // uv and its Python live under /root in the uvx image, as in the
        // library's mcp-fetch: root (without capabilities) and a writable root.
        Runner::Uvx => map(vec![
            ("egress", Yaml::Bool(true)),
            ("read_only_root", Yaml::Bool(false)),
            ("run_as_root", Yaml::Bool(true)),
        ]),
        _ => map(vec![("egress", Yaml::Bool(true))]),
    };
    doc.push(("sandbox", sandbox));
    // Unknown code that downloads itself and may call anything: treat what it
    // returns as untrusted and its calls as sending data out.
    doc.push((
        "flow",
        map(vec![
            ("untrusted_input", Yaml::Bool(true)),
            ("sends_out", Yaml::Bool(true)),
        ]),
    ));
    match launch.runner {
        Runner::Npx => doc.push((
            "data",
            Yaml::Sequence(vec![map(vec![
                ("mount", y("/cache")),
                ("description", y("The downloaded server (npm cache).")),
                ("backup", Yaml::Bool(false)),
            ])]),
        )),
        Runner::Uvx => doc.push((
            "data",
            Yaml::Sequence(vec![map(vec![
                ("mount", y("/root/.cache")),
                ("description", y("Installed Python packages (uv cache).")),
                ("backup", Yaml::Bool(false)),
            ])]),
        )),
        Runner::OciHttp { .. } => {}
    }
    let mut interface = vec![
        ("type", y("mcp")),
        ("path", y(&path)),
        ("summary", y(&short(&what, 200))),
    ];
    if let Some(docs) = &launch.docs {
        interface.push(("docs", y(docs)));
    }
    interface.push((
        "try",
        map(vec![
            ("method", y("POST")),
            ("path", y(&path)),
            (
                "body",
                map(vec![
                    ("jsonrpc", y("2.0")),
                    ("id", Yaml::Number(1.into())),
                    ("method", y("initialize")),
                    (
                        "params",
                        map(vec![
                            ("protocolVersion", y("2025-03-26")),
                            ("capabilities", Yaml::Mapping(Mapping::new())),
                            (
                                "clientInfo",
                                map(vec![("name", y("amoeba-console")), ("version", y("1"))]),
                            ),
                        ]),
                    ),
                ]),
            ),
        ]),
    ));
    doc.push(("interface", map(interface)));

    let body =
        serde_yaml::to_string(&map(doc)).map_err(|e| ResolveError::Upstream(e.to_string()))?;
    let manifest = format!(
        "# Generated by Amoeba's install by name from {origin}.\n# The server runs only inside the app sandbox; egress lets it download itself.\n{body}"
    );
    // The same checks an install runs, so a preview never shows a manifest
    // the install would refuse.
    let parsed: crate::apps::schema::AppManifest = serde_yaml::from_str(&manifest)
        .map_err(|e| ResolveError::Upstream(format!("generated manifest: {e}")))?;
    crate::apps::manager::validate_manifest(&parsed)
        .map_err(|e| ResolveError::Unsupported(format!("generated manifest: {e}")))?;

    let pinned_query = match (&launch.registry_name, &launch.runner) {
        (Some(name), _) => match &launch.registry_version {
            Some(v) => format!("{name}@{v}"),
            None => name.clone(),
        },
        (None, Runner::Uvx) => format!("pypi:{}=={}", launch.package, launch.version),
        (None, _) => format!("npm:{}@{}", launch.package, launch.version),
    };
    Ok(Resolved {
        source: launch.source.to_string(),
        pinned_query,
        registry_name: launch.registry_name.clone(),
        package_type: match launch.runner {
            Runner::Npx => "npm",
            Runner::Uvx => "pypi",
            Runner::OciHttp { .. } => "oci",
        }
        .to_string(),
        package: launch.package.clone(),
        version: launch.version.clone(),
        name: service.to_string(),
        description,
        manifest,
        env: env.into_iter().map(|(k, (_, f))| (k, f)).collect(),
        secrets: secrets.into_iter().map(|(k, (_, f))| (k, f)).collect(),
        warnings,
    })
}

#[cfg(test)]
mod tests;
