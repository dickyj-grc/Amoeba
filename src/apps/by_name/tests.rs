//! Resolver tests against a mock registry, npm and PyPI on localhost: no
//! real network.

use super::*;
use crate::apps::schema::{AppManifest, AppSpec};
use axum::http::{StatusCode, Uri};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

/// One mock server for all three sources: `docs` answers GETs by path,
/// `servers` answers `/v0/servers?search=&version=` like the MCP Registry.
async fn mock(docs: Vec<(&str, Value)>, servers: Vec<Value>) -> PackageSources {
    let docs: Arc<HashMap<String, Value>> =
        Arc::new(docs.into_iter().map(|(k, v)| (k.to_string(), v)).collect());
    let servers = Arc::new(servers);
    let app = axum::Router::new().fallback(move |uri: Uri| {
        let docs = docs.clone();
        let servers = servers.clone();
        async move {
            if uri.path() == "/v0/servers" {
                let params: HashMap<String, String> =
                    url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
                        .into_owned()
                        .collect();
                let search = params.get("search").cloned().unwrap_or_default();
                let version = params.get("version").cloned().unwrap_or("latest".into());
                let found: Vec<Value> = servers
                    .iter()
                    .filter(|s| {
                        s["server"]["name"].as_str().unwrap_or("").contains(&search)
                            && (if version == "latest" {
                                s["latest"] == true
                            } else {
                                s["server"]["version"] == version.as_str()
                            })
                    })
                    .cloned()
                    .collect();
                return (StatusCode::OK, axum::Json(json!({ "servers": found })));
            }
            match docs.get(uri.path()) {
                Some(doc) => (StatusCode::OK, axum::Json(doc.clone())),
                None => (
                    StatusCode::NOT_FOUND,
                    axum::Json(json!({"error": "not found"})),
                ),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    PackageSources::all_at(&format!("http://{addr}"))
}

fn manifest_of(r: &Resolved) -> AppManifest {
    let m: AppManifest = serde_yaml::from_str(&r.manifest).unwrap();
    crate::apps::manager::validate_manifest(&m).unwrap();
    // Only keys docs/manifest.md documents.
    let schema: Value = serde_json::from_str(crate::apps::check::MANIFEST_SCHEMA).unwrap();
    let doc: Yaml = serde_yaml::from_str(&r.manifest).unwrap();
    let problems = crate::apps::check::schema_problems(&doc, &schema, &r.name);
    assert!(problems.is_empty(), "{problems:?}");
    m
}

fn command_of(m: &AppManifest) -> Vec<String> {
    match &m.app {
        AppSpec::Image { command, .. } => command.clone(),
        AppSpec::Compose { .. } => panic!("expected an image app"),
    }
}

fn image_of(m: &AppManifest) -> String {
    match &m.app {
        AppSpec::Image { image, .. } => image.clone(),
        AppSpec::Compose { .. } => panic!("expected an image app"),
    }
}

// @lat: [[install-by-name#Tests#Parses names]]
#[test]
fn parses_registry_npm_and_pypi_names() {
    assert_eq!(
        parse_query("io.github.owner/server").unwrap(),
        NameQuery::Registry {
            name: "io.github.owner/server".into(),
            version: None
        }
    );
    assert_eq!(
        parse_query(" io.github.owner/server@1.2.0 ").unwrap(),
        NameQuery::Registry {
            name: "io.github.owner/server".into(),
            version: Some("1.2.0".into())
        }
    );
    assert_eq!(
        parse_query("@modelcontextprotocol/server-memory@0.6.2").unwrap(),
        NameQuery::Npm {
            package: "@modelcontextprotocol/server-memory".into(),
            version: Some("0.6.2".into())
        }
    );
    assert_eq!(
        parse_query("npm:mcp-server-x").unwrap(),
        NameQuery::Npm {
            package: "mcp-server-x".into(),
            version: None
        }
    );
    assert_eq!(
        parse_query("pypi:mcp-server-time==0.6.2").unwrap(),
        NameQuery::Pypi {
            package: "mcp-server-time".into(),
            version: Some("0.6.2".into())
        }
    );
    assert_eq!(
        parse_query("pypi:Mcp_Server.Time").unwrap(),
        NameQuery::Pypi {
            package: "Mcp_Server.Time".into(),
            version: None
        }
    );
    // Anything that could leave a URL path or a shell word is refused.
    for bad in [
        "",
        "foo;rm -rf /",
        "npm:../etc/passwd",
        "npm:Foo",
        "pypi:pkg==1.0;id",
        "io.github.owner/ser ver",
        "npm:x@$(id)",
        "pypi:-x",
    ] {
        assert!(
            matches!(parse_query(bad), Err(ResolveError::BadRequest(_))),
            "{bad:?} should be refused"
        );
    }
}

// @lat: [[install-by-name#Tests#npm pinned and bridged]]
#[tokio::test]
async fn npm_latest_is_pinned_and_bridged_over_http() {
    let sources = mock(
        vec![(
            "/@acme/mcp-notes/latest",
            json!({"name": "@acme/mcp-notes", "version": "1.4.2", "description": "Notes over MCP."}),
        )],
        vec![],
    )
    .await;
    let r = resolve(&sources, &parse_query("@acme/mcp-notes").unwrap(), None)
        .await
        .unwrap();
    assert_eq!(r.source, "npm");
    assert_eq!(r.version, "1.4.2");
    assert_eq!(r.pinned_query, "npm:@acme/mcp-notes@1.4.2");
    assert_eq!(r.name, "mcp-notes");
    let m = manifest_of(&r);
    assert_eq!(m.name, "mcp-notes");
    assert_eq!(m.version, "1.4.2");
    assert_eq!(image_of(&m), NODE_BRIDGE_IMAGE);
    let cmd = command_of(&m);
    assert_eq!(cmd[0], "--stdio");
    assert_eq!(cmd[1], "npx --yes @acme/mcp-notes@1.4.2");
    assert!(cmd.contains(&"${PORT}".to_string()));
    assert_eq!(m.placement.cooldown_seconds, Some(300), "scales to zero");
    assert!(m.local_upstream);
    assert_eq!(m.permissions["add"], ["admin", "mcp:mcp-notes"]);
    let sandbox = m.sandbox.unwrap();
    assert!(sandbox.egress, "npx downloads the package");
    assert!(sandbox.read_only_root && !sandbox.run_as_root);
    assert_eq!(m.data[0].mount, "/cache");
    assert_eq!(
        m.schema.env["NPM_CONFIG_CACHE"].default.as_deref(),
        Some("/cache/npm")
    );
    assert_eq!(m.interface.unwrap().path.as_deref(), Some("/mcp"));
    assert!(r.secrets.is_empty());

    // An exact version is checked, and a missing one is a 404.
    let missing = resolve(
        &sources,
        &parse_query("npm:@acme/mcp-notes@9.9.9").unwrap(),
        None,
    )
    .await;
    assert!(
        matches!(missing, Err(ResolveError::NotFound(_))),
        "{missing:?}"
    );
}

// @lat: [[install-by-name#Tests#PyPI pinned with uvx]]
#[tokio::test]
async fn pypi_latest_is_pinned_and_run_with_uvx() {
    let sources = mock(
        vec![
            (
                "/pypi/mcp-server-time/json",
                json!({"info": {"name": "mcp-server-time", "version": "0.6.2", "summary": "Time tools."}}),
            ),
            (
                "/pypi/mcp-server-time/0.5.0/json",
                json!({"info": {"name": "mcp-server-time", "version": "0.5.0", "summary": "Time tools."}}),
            ),
        ],
        vec![],
    )
    .await;
    let r = resolve(
        &sources,
        &parse_query("pypi:mcp-server-time").unwrap(),
        Some("clock"),
    )
    .await
    .unwrap();
    assert_eq!(r.pinned_query, "pypi:mcp-server-time==0.6.2");
    let m = manifest_of(&r);
    assert_eq!(m.name, "clock");
    assert_eq!(m.permissions["read"], ["admin", "mcp:clock"]);
    assert_eq!(image_of(&m), UVX_BRIDGE_IMAGE);
    assert_eq!(command_of(&m)[1], "uvx mcp-server-time==0.6.2");
    let sandbox = m.sandbox.unwrap();
    assert!(sandbox.egress && sandbox.run_as_root && !sandbox.read_only_root);
    assert_eq!(m.data[0].mount, "/root/.cache");

    let r = resolve(
        &sources,
        &parse_query("pypi:mcp-server-time==0.5.0").unwrap(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(r.version, "0.5.0");
    let bad_name = resolve(
        &sources,
        &parse_query("pypi:mcp-server-time").unwrap(),
        Some("Bad Name"),
    )
    .await;
    assert!(matches!(bad_name, Err(ResolveError::BadRequest(_))));
    let missing = resolve(&sources, &parse_query("pypi:no-such-pkg").unwrap(), None).await;
    assert!(matches!(missing, Err(ResolveError::NotFound(_))));
}

/// A registry entry with an npm package, env vars and arguments.
fn weather_server(package_version: Option<&str>) -> Value {
    let mut package = json!({
        "registryType": "npm",
        "identifier": "@acme/weather-mcp",
        "transport": {"type": "stdio"},
        "packageArguments": [
            {"type": "named", "name": "--units", "value": "metric"},
            {"type": "positional", "valueHint": "data_dir", "isRequired": true,
             "description": "Folder the server reads."},
            {"type": "positional", "value": "it's ok"}
        ],
        "environmentVariables": [
            {"name": "WEATHER_API_KEY", "description": "API key.", "isRequired": true, "isSecret": true},
            {"name": "WEATHER_REGION", "description": "Region.", "default": "eu", "choices": ["eu", "us"]},
            {"name": "PORT", "description": "Not allowed."}
        ]
    });
    if let Some(v) = package_version {
        package["version"] = json!(v);
    }
    json!({
        "server": {
            "name": "io.github.acme/weather",
            "description": "Weather forecasts.",
            "version": "2.0.0",
            "repository": {"url": "https://github.com/acme/weather", "source": "github"},
            "packages": [package]
        },
        "latest": true
    })
}

// @lat: [[install-by-name#Tests#Registry package with inputs]]
#[tokio::test]
async fn registry_npm_package_surfaces_env_secrets_and_arguments() {
    let sources = mock(
        vec![(
            "/@acme/weather-mcp/2.0.1",
            json!({"version": "2.0.1", "description": "npm text"}),
        )],
        vec![weather_server(Some("2.0.1"))],
    )
    .await;
    let r = resolve(
        &sources,
        &parse_query("io.github.acme/weather").unwrap(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(r.source, "registry");
    assert_eq!(r.registry_name.as_deref(), Some("io.github.acme/weather"));
    assert_eq!(r.pinned_query, "io.github.acme/weather@2.0.0");
    assert_eq!(r.version, "2.0.1");
    assert_eq!(r.name, "weather");
    assert!(r.secrets["WEATHER_API_KEY"].required);
    assert_eq!(r.env["WEATHER_REGION"].default.as_deref(), Some("eu"));
    assert_eq!(
        r.env["WEATHER_REGION"].options.as_deref(),
        Some(&["eu".to_string(), "us".to_string()][..])
    );
    assert!(
        r.env["MCP_ARG_DATA_DIR"].required,
        "a required argument becomes a setting"
    );
    assert!(!r.env.contains_key("PORT"));
    assert!(r.warnings.iter().any(|w| w.contains("PORT")));
    let m = manifest_of(&r);
    assert_eq!(
        command_of(&m)[1],
        r#"npx --yes @acme/weather-mcp@2.0.1 --units metric "$MCP_ARG_DATA_DIR" 'it'\''s ok'"#
    );
    assert!(m.schema.secrets["WEATHER_API_KEY"].required);
    assert_eq!(
        m.interface.unwrap().docs.as_deref(),
        Some("https://github.com/acme/weather")
    );
    let source = r.app_source();
    assert_eq!(source.kind, "registry");
    assert_eq!(source.id.as_deref(), Some("io.github.acme/weather"));
    assert_eq!(source.version.as_deref(), Some("2.0.1"));
}

// @lat: [[install-by-name#Tests#Registry version pinned through npm]]
#[tokio::test]
async fn registry_package_without_version_is_pinned_through_npm() {
    let sources = mock(
        vec![("/@acme/weather-mcp/latest", json!({"version": "2.1.0"}))],
        vec![weather_server(None)],
    )
    .await;
    let r = resolve(
        &sources,
        &parse_query("io.github.acme/weather").unwrap(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(r.version, "2.1.0");
    assert!(r.manifest.contains("@acme/weather-mcp@2.1.0"));
}

// @lat: [[install-by-name#Tests#Registry refusals]]
#[tokio::test]
async fn registry_refuses_unknown_remote_only_and_foreign_registries() {
    let remote = json!({
        "server": {
            "name": "io.github.acme/hosted",
            "version": "1.0.0",
            "remotes": [{"type": "streamable-http", "url": "https://mcp.acme.example/mcp"}]
        },
        "latest": true
    });
    let foreign = json!({
        "server": {
            "name": "io.github.acme/foreign",
            "version": "1.0.0",
            "packages": [{"registryType": "npm", "registryBaseUrl": "https://npm.evil.example",
                          "identifier": "x", "version": "1.0.0"}]
        },
        "latest": true
    });
    let sources = mock(vec![], vec![remote, foreign]).await;
    let missing = resolve(
        &sources,
        &parse_query("io.github.acme/nothing").unwrap(),
        None,
    )
    .await;
    assert!(
        matches!(missing, Err(ResolveError::NotFound(_))),
        "{missing:?}"
    );
    let hosted = resolve(
        &sources,
        &parse_query("io.github.acme/hosted").unwrap(),
        None,
    )
    .await;
    assert!(
        matches!(&hosted, Err(ResolveError::Unsupported(m)) if m.contains("https://mcp.acme.example/mcp")),
        "{hosted:?}"
    );
    let foreign = resolve(
        &sources,
        &parse_query("io.github.acme/foreign").unwrap(),
        None,
    )
    .await;
    assert!(
        matches!(foreign, Err(ResolveError::Unsupported(_))),
        "{foreign:?}"
    );
}

// @lat: [[install-by-name#Tests#OCI image over HTTP]]
#[tokio::test]
async fn registry_oci_http_image_runs_as_is() {
    let server = json!({
        "server": {
            "name": "io.github.acme/imgsrv",
            "version": "3.1.0",
            "packages": [
                {"registryType": "oci", "identifier": "ghcr.io/acme/imgsrv", "version": "3.1.0",
                 "transport": {"type": "streamable-http", "url": "http://localhost:9000/rpc"}},
                {"registryType": "oci", "identifier": "ghcr.io/acme/imgsrv-stdio", "version": "3.1.0",
                 "transport": {"type": "stdio"}}
            ]
        },
        "latest": true
    });
    let sources = mock(vec![], vec![server]).await;
    let r = resolve(
        &sources,
        &parse_query("io.github.acme/imgsrv").unwrap(),
        None,
    )
    .await
    .unwrap();
    let m = manifest_of(&r);
    assert_eq!(image_of(&m), "ghcr.io/acme/imgsrv:3.1.0");
    assert_eq!(m.placement.port, 9000);
    assert_eq!(m.interface.as_ref().unwrap().path.as_deref(), Some("/rpc"));
    assert!(command_of(&m).is_empty());
}

#[test]
fn quotes_shell_words_and_derives_service_names() {
    assert_eq!(sh_quote("@a/b@1.0.0"), "@a/b@1.0.0");
    assert_eq!(sh_quote("a b"), "'a b'");
    assert_eq!(sh_quote("$(id)"), "'$(id)'");
    assert_eq!(sh_quote(""), "''");
    assert_eq!(service_name_for("io.github.Acme/My_Server"), "my-server");
    assert_eq!(service_name_for("@scope/--"), "mcp-server");
    assert!(is_exact_version("1.2.3-beta.1"));
    assert!(!is_exact_version("latest"));
    assert!(!is_exact_version("next"));
}
