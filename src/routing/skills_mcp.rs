//! The MCP Skills extension (SEP-2640) on `/mcp` and `/mcp/hub`: the
//! skill library in amoeba-skills, served to Skills-capable clients as
//! `skill://<name>/<file>` resources with `skills/list`, `skills/get`,
//! `resources/read` and `resources/directory/read`.
//!
//! This module is only the serving layer. Git, proposals, review and the
//! Access Catalog grants in amoeba-skills stay the source of truth: a skill
//! is listed to a caller exactly when its hub tool (`<name>_read`) is
//! approved and granted to them ([`catalog_mcp::may_call`]), so `skills/list`
//! and `search_tools` never disagree. Every read goes through the proxy as
//! that caller, with the skill tool's pin attached, so the gateway checks
//! the grant again on each request. A skill the caller may not read gets the
//! same error as one that does not exist.
//!
//! The extension is still young, so the whole binding lives here.

// @lat: [[skills#Skills over MCP]]

use super::{
    catalog_mcp::{self, BoundCall},
    hub::HubCall,
    mcp_protocol::{Cache, INVALID_PARAMS, RequestContext, RpcError, Server},
    proxy,
};
use crate::{apps::hub::IndexedTool, auth::Claims, state::AppState};
use axum::{
    body::{Body, to_bytes},
    extract::{Path, State},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tracing::warn;

/// The extension's key in `capabilities.extensions`.
pub const EXTENSION: &str = "io.modelcontextprotocol/skills";
const SCHEME: &str = "skill://";
/// Larger than any skill amoeba-skills accepts (1 MiB in all).
const MAX_BODY: usize = 4 * 1024 * 1024;
/// A listing depends on the caller's grants; only they may reuse it, and
/// briefly, since a publish changes digests.
const LIST_CACHE: Cache = Cache {
    ttl: Duration::from_secs(30),
    public: false,
};

/// Added to a server's instructions when skills are served.
pub const INSTRUCTIONS: &str = "This gateway serves company skills over the MCP Skills extension. Before a task, check skills/list (or search_tools) for a skill that covers it, read its skill://<name>/SKILL.md first and follow it.";

/// A skill the caller may read: where it lives and the hub tool that grants it.
#[derive(Debug, Clone)]
struct Granted {
    service: String,
    name: String,
    tool: IndexedTool,
}

/// Skill read tools of every catalog service, by skill name. The first
/// service (by name) wins when two libraries publish the same name, so one
/// `skill://<name>` always means one skill.
fn skill_tools(state: &AppState) -> BTreeMap<String, (String, IndexedTool)> {
    let catalog = state.catalog.load();
    let mut skills = BTreeMap::new();
    for (service, cfg) in &catalog.services {
        if !catalog_mcp::uses_catalog(cfg) {
            continue;
        }
        for tool in state.tool_index.service_tools(service) {
            let Some(name) = tool
                .catalog
                .as_ref()
                .and_then(|b| b.skill_name())
                .map(str::to_string)
            else {
                continue;
            };
            skills
                .entry(name)
                .or_insert_with(|| (service.clone(), tool));
        }
    }
    skills
}

/// Whether any skill library is installed, whoever asks: decides whether
/// the extension is declared.
pub fn installed(state: &AppState) -> bool {
    !skill_tools(state).is_empty()
}

/// The skills `claims` may read now.
fn granted(state: &AppState, claims: &Claims) -> Vec<Granted> {
    let catalog = state.catalog.load();
    skill_tools(state)
        .into_iter()
        .filter_map(|(name, (service, tool))| {
            let cfg = catalog.services.get(&service)?;
            catalog_mcp::may_call(&service, cfg, claims, &tool).then_some(Granted {
                service,
                name,
                tool,
            })
        })
        .collect()
}

fn granted_one(state: &AppState, claims: &Claims, name: &str) -> Option<Granted> {
    granted(state, claims).into_iter().find(|g| g.name == name)
}

/// Adds `resources` and the extension to a server's capabilities when a
/// library is installed.
pub fn add_capabilities(state: &AppState, capabilities: &mut Value) {
    if !installed(state) {
        return;
    }
    capabilities["resources"] = json!({"subscribe": false, "listChanged": false});
    capabilities["extensions"] = json!({ EXTENSION: {"directoryRead": true} });
}

/// The server's instructions, with the skills pointer when a library is installed.
pub fn instructions(state: &AppState, base: Option<&str>) -> Option<String> {
    match (base, installed(state)) {
        (Some(base), true) => Some(format!("{base} {INSTRUCTIONS}")),
        (None, true) => Some(INSTRUCTIONS.to_string()),
        (base, false) => base.map(str::to_string),
    }
}

/// The error for a URI that is not a skill this caller may read: the same
/// whether the skill is unknown, not granted or the URI malformed, so a
/// caller cannot tell which skills exist.
fn unknown(uri: &str) -> RpcError {
    RpcError::new(INVALID_PARAMS, format!("Unknown resource: {uri}"))
}

/// A `skill://<name>[/<path>]` URI split into skill name and file path
/// (empty for the skill's root directory).
fn parse(uri: &str) -> Option<(&str, &str)> {
    let rest = uri.strip_prefix(SCHEME)?;
    let (name, path) = match rest.split_once('/') {
        // Directory URIs have no trailing slash (SEP-2640).
        Some((_, "")) => return None,
        Some(split) => split,
        None => (rest, ""),
    };
    let safe = |part: &str| {
        !part.is_empty()
            && !matches!(part, "." | "..")
            && !part.starts_with('.')
            && !part.contains(['\\', '?', '#', '%'])
            && !part.chars().any(char::is_control)
    };
    (safe(name) && (path.is_empty() || path.split('/').all(safe))).then_some((name, path))
}

fn file_uri(name: &str, path: &str) -> String {
    format!("{SCHEME}{name}/{path}")
}

fn mime_type(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("md") => "text/markdown",
        Some("py") => "text/x-python",
        Some("sh") => "text/x-shellscript",
        Some("js" | "mjs") => "text/javascript",
        Some("ts") => "text/x-typescript",
        Some("json") => "application/json",
        Some("yaml" | "yml") => "application/yaml",
        Some("csv") => "text/csv",
        Some("html") => "text/html",
        _ => "text/plain",
    }
}

/// One GET to the skills service as the caller, through the proxy, with the
/// skill tool's pin attached: roles, the per-skill grant, the approval and
/// the request record all apply as for a hub call.
async fn fetch(
    state: &Arc<AppState>,
    claims: &Claims,
    skill: &Granted,
    suffix: &str,
    query: &[(&str, &str)],
) -> Result<Value, RpcError> {
    let subpath = format!("skills/{}{suffix}", skill.name);
    let mut uri = format!("/{subpath}");
    if !query.is_empty() {
        let mut encode = url::form_urlencoded::Serializer::new(String::new());
        for (key, value) in query {
            encode.append_pair(key, value);
        }
        uri.push('?');
        uri.push_str(&encode.finish());
    }
    let mut request = Request::builder()
        .method("GET")
        .uri(uri)
        .header("accept", "application/json")
        .body(Body::empty())
        .map_err(|_| RpcError::new(-32603, "invalid skill request"))?;
    request.extensions_mut().insert(HubCall(claims.clone()));
    request.extensions_mut().insert(BoundCall {
        name: skill.tool.name.clone(),
        fingerprint: skill.tool.fingerprint.clone(),
    });
    let response = Box::pin(proxy::proxy_handler(
        State(state.clone()),
        Path((skill.service.clone(), subpath)),
        None,
        request,
    ))
    .await
    .unwrap_or_else(axum::response::IntoResponse::into_response);
    let status = response.status();
    let bytes = to_bytes(response.into_body(), MAX_BODY)
        .await
        .map_err(|_| RpcError::new(-32603, "the skill was too large to read"))?;
    if status == StatusCode::NOT_FOUND {
        return Err(RpcError::new(INVALID_PARAMS, "not found"));
    }
    if status == StatusCode::SERVICE_UNAVAILABLE || status == StatusCode::TOO_MANY_REQUESTS {
        return Err(RpcError::new(
            -32603,
            "The skill library is starting; try again in a few seconds",
        ));
    }
    if !status.is_success() {
        return Err(RpcError::new(
            -32603,
            format!("The skill library answered {status}"),
        ));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| RpcError::new(-32603, "The skill library answered with invalid JSON"))
}

/// The SEP-2640 entry for one skill, from the service's manifest. `None`
/// when the manifest does not describe a valid skill of that name.
fn entry(name: &str, manifest: &Value) -> Option<Value> {
    let frontmatter = manifest.get("frontmatter").filter(|f| f.is_object())?;
    if frontmatter.get("name").and_then(Value::as_str) != Some(name) {
        return None;
    }
    let files = manifest.get("files")?.as_array()?;
    let mut resources = Vec::with_capacity(files.len());
    for file in files {
        let path = file.get("path")?.as_str()?;
        let digest = file.get("digest")?.as_str()?;
        let size = file.get("size")?.as_u64()?;
        if !digest.starts_with("sha256:") || digest.len() != 71 {
            return None;
        }
        resources.push(json!({"uri": file_uri(name, path), "digest": digest, "size": size}));
    }
    let uri = file_uri(name, "SKILL.md");
    if !resources.iter().any(|r| r["uri"] == uri) {
        return None;
    }
    Some(json!({"uri": uri, "frontmatter": frontmatter, "resources": resources}))
}

async fn manifest(
    state: &Arc<AppState>,
    claims: &Claims,
    skill: &Granted,
) -> Result<Value, RpcError> {
    fetch(state, claims, skill, "/manifest", &[]).await
}

/// `skills/list`: every skill the caller may read, each a complete entry.
/// A skill whose manifest cannot be read is left out, not the whole list.
async fn list(state: &Arc<AppState>, claims: &Claims) -> Value {
    let skills = granted(state, claims);
    let manifests =
        futures_util::future::join_all(skills.iter().map(|skill| manifest(state, claims, skill)))
            .await;
    let entries: Vec<Value> = skills
        .iter()
        .zip(manifests)
        .filter_map(|(skill, manifest)| match manifest {
            Ok(m) => entry(&skill.name, &m).or_else(|| {
                warn!(skill = %skill.name, "skill manifest does not describe the skill; left out");
                None
            }),
            Err(e) => {
                warn!(skill = %skill.name, error = %e.message, "skill manifest unreadable; left out");
                None
            }
        })
        .collect();
    json!({"skills": entries})
}

/// `skills/get`: one skill's entry, by its `SKILL.md` URI.
async fn get(state: &Arc<AppState>, claims: &Claims, params: &Value) -> Result<Value, RpcError> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some((name, "SKILL.md")) = parse(uri) else {
        return Err(unknown(uri));
    };
    let skill = granted_one(state, claims, name).ok_or_else(|| unknown(uri))?;
    let manifest = manifest(state, claims, &skill).await.map_err(|e| {
        if e.code == INVALID_PARAMS {
            unknown(uri)
        } else {
            e
        }
    })?;
    let entry = entry(name, &manifest).ok_or_else(|| unknown(uri))?;
    Ok(json!({"skill": entry}))
}

/// `resources/read` of one skill file. Always the live version: a host that
/// holds an older entry sees the digest differ and refreshes, as SEP-2640
/// describes. A `SKILL.md` read is recorded in the ledger.
async fn read(state: &Arc<AppState>, claims: &Claims, params: &Value) -> Result<Value, RpcError> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some((name, path)) = parse(uri) else {
        return Err(unknown(uri));
    };
    if path.is_empty() {
        return Err(unknown(uri));
    }
    let skill = granted_one(state, claims, name).ok_or_else(|| unknown(uri))?;
    let query: Vec<(&str, &str)> = if path == "SKILL.md" {
        Vec::new()
    } else {
        vec![("file", path)]
    };
    let answer = fetch(state, claims, &skill, "", &query)
        .await
        .map_err(|e| {
            if e.code == INVALID_PARAMS {
                unknown(uri)
            } else {
                e
            }
        })?;
    let text = answer
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new(-32603, "The skill library answered without content"))?;
    if path == "SKILL.md" {
        let version = answer.get("version").and_then(Value::as_str).unwrap_or("");
        note_activation(state, claims, &skill, version).await;
    }
    Ok(json!({"contents": [{"uri": uri, "mimeType": mime_type(path), "text": text}]}))
}

/// `resources/directory/read`: the direct children of a skill directory,
/// from the skill's file list.
async fn directory(
    state: &Arc<AppState>,
    claims: &Claims,
    params: &Value,
) -> Result<Value, RpcError> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some((name, dir)) = parse(uri) else {
        return Err(unknown(uri));
    };
    let skill = granted_one(state, claims, name).ok_or_else(|| unknown(uri))?;
    let manifest = manifest(state, claims, &skill).await.map_err(|e| {
        if e.code == INVALID_PARAMS {
            unknown(uri)
        } else {
            e
        }
    })?;
    let paths: Vec<&str> = manifest
        .get("files")
        .and_then(Value::as_array)
        .map(|files| files.iter().filter_map(|f| f["path"].as_str()).collect())
        .unwrap_or_default();
    let children = children(name, dir, &paths).ok_or_else(|| unknown(uri))?;
    Ok(json!({"resources": children}))
}

/// The direct children of `dir` among a skill's file paths, or `None` when
/// `dir` is not a directory of the skill (a file, or nothing).
fn children(name: &str, dir: &str, paths: &[&str]) -> Option<Vec<Value>> {
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let mut files = BTreeMap::new();
    let mut dirs = BTreeMap::new();
    for path in paths {
        let Some(rest) = path.strip_prefix(&prefix) else {
            continue;
        };
        match rest.split_once('/') {
            Some((sub, _)) => {
                dirs.insert(sub.to_string(), format!("{prefix}{sub}"));
            }
            None => {
                files.insert(rest.to_string(), path.to_string());
            }
        }
    }
    if files.is_empty() && dirs.is_empty() {
        return None;
    }
    let mut out: Vec<Value> = files
        .into_iter()
        .map(|(child, path)| {
            json!({"uri": file_uri(name, &path), "name": child, "mimeType": mime_type(&path)})
        })
        .collect();
    out.extend(dirs.into_iter().map(|(child, path)| {
        json!({"uri": file_uri(name, &path), "name": child, "mimeType": "inode/directory"})
    }));
    Some(out)
}

/// `resources/list`: each readable skill's `SKILL.md`, from the tool index,
/// without waking the library.
fn resources(state: &AppState, claims: &Claims) -> Value {
    let list: Vec<Value> = granted(state, claims)
        .iter()
        .map(|skill| {
            json!({
                "uri": file_uri(&skill.name, "SKILL.md"),
                "name": skill.name,
                "mimeType": "text/markdown",
            })
        })
        .collect();
    json!({"resources": list})
}

/// Records a `SKILL.md` read as `skill.activated` in the work ledger: the
/// skill's name and version, never its content.
async fn note_activation(state: &AppState, claims: &Claims, skill: &Granted, version: &str) {
    let Some(ledger) = state.ledger.get() else {
        return;
    };
    let mut event = crate::ledger::call_event(
        ledger.ingress(),
        claims,
        "call_tool",
        &json!({"service": skill.service, "tool": activation_tool(&skill.name)}),
        "ok",
        None,
    );
    event.reason = (!version.is_empty()).then(|| version.chars().take(64).collect());
    ledger.record(event).await;
}

/// The ledger's tool name for reading a skill's `SKILL.md`.
pub fn activation_tool(name: &str) -> String {
    format!("skill.activated:{name}")
}

/// Answers a Skills extension method, or `None` when `method` is not one or
/// no skill library is installed (the server then answers "method not found").
pub async fn handle(
    state: &Arc<AppState>,
    ctx: &RequestContext,
    server: &Server,
    claims: &Claims,
    method: &str,
    params: &Value,
) -> Option<Result<Value, RpcError>> {
    if !matches!(
        method,
        "skills/list"
            | "skills/get"
            | "resources/list"
            | "resources/templates/list"
            | "resources/read"
            | "resources/directory/read"
    ) || !installed(state)
    {
        return None;
    }
    let (result, cache) = match method {
        "skills/list" => (Ok(list(state, claims).await), Some(LIST_CACHE)),
        "skills/get" => (get(state, claims, params).await, None),
        "resources/list" => (Ok(resources(state, claims)), Some(LIST_CACHE)),
        "resources/templates/list" => (Ok(json!({"resourceTemplates": []})), Some(LIST_CACHE)),
        "resources/read" => (read(state, claims, params).await, None),
        _ => (directory(state, claims, params).await, None),
    };
    Some(result.map(|value| ctx.complete(server, value, cache)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_skill_uris() {
        assert_eq!(parse("skill://tone/SKILL.md"), Some(("tone", "SKILL.md")));
        assert_eq!(
            parse("skill://tone/references/a.md"),
            Some(("tone", "references/a.md"))
        );
        assert_eq!(parse("skill://tone"), Some(("tone", "")));
        for bad in [
            "file://tone/SKILL.md",
            "skill://",
            "skill://tone/../x",
            "skill://tone/.git/config",
            "skill://tone/a%2F..",
            "skill://tone//SKILL.md",
            "skill://tone/",
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn entries_follow_sep_2640() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let manifest = json!({
            "version": "abc",
            "frontmatter": {"name": "tone", "description": "Write in our tone", "metadata": {"triggers": "x"}},
            "files": [
                {"path": "SKILL.md", "size": 10, "digest": digest},
                {"path": "references/a.md", "size": 3, "digest": digest},
            ],
        });
        let e = entry("tone", &manifest).unwrap();
        assert_eq!(e["uri"], "skill://tone/SKILL.md");
        assert_eq!(e["frontmatter"]["metadata"]["triggers"], "x");
        assert_eq!(e["resources"][1]["uri"], "skill://tone/references/a.md");
        assert_eq!(e["resources"][1]["size"], 3);
        // The frontmatter name must match the URI, SKILL.md must be listed,
        // and digests must be full SHA-256.
        assert!(entry("other", &manifest).is_none());
        let mut no_skill_md = manifest.clone();
        no_skill_md["files"].as_array_mut().unwrap().remove(0);
        assert!(entry("tone", &no_skill_md).is_none());
        let mut short = manifest.clone();
        short["files"][0]["digest"] = json!("sha256:ab12");
        assert!(entry("tone", &short).is_none());
    }

    #[test]
    fn directory_children() {
        let paths = [
            "SKILL.md",
            "templates/a.md",
            "templates/regional/eu.md",
            "scripts/run.py",
        ];
        let root = children("pdf", "", &paths).unwrap();
        let names: Vec<_> = root.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["SKILL.md", "scripts", "templates"]);
        assert_eq!(root[2]["mimeType"], "inode/directory");
        assert_eq!(root[2]["uri"], "skill://pdf/templates");
        let templates = children("pdf", "templates", &paths).unwrap();
        assert_eq!(templates[0]["uri"], "skill://pdf/templates/a.md");
        assert_eq!(templates[1]["uri"], "skill://pdf/templates/regional");
        assert!(
            children("pdf", "templates/a.md", &paths).is_none(),
            "a file"
        );
        assert!(children("pdf", "nope", &paths).is_none());
    }
}
