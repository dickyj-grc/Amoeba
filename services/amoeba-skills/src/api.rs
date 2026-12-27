//! HTTP handlers. Reading a skill is open to any caller the gateway let
//! through (the gateway grants each skill per role). Proposing needs a
//! signed-in user. Reviewing, publishing, archiving, rolling back and
//! exporting are for admins, and have no MCP tools: a prompt-injected agent
//! must not be able to publish instructions other people's agents follow.

use crate::store::{Proposal, ProposalInput};
use crate::validate::{Runs, is_safe_path};
use crate::{ApiError, Identity, Service};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

type Res = Result<Response, ApiError>;

fn admin(svc: &Service, headers: &HeaderMap) -> Result<Identity, ApiError> {
    let who = Identity::from_request(svc, headers)?;
    if !who.is_admin() {
        return Err(ApiError::forbidden("only administrators can do this"));
    }
    Ok(who)
}

fn user(svc: &Service, headers: &HeaderMap) -> Result<Identity, ApiError> {
    let who = Identity::from_request(svc, headers)?;
    if who.user.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "sign in to use skills",
        ));
    }
    Ok(who)
}

fn bad_request(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "bad-request", message)
}

fn parse_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|e| bad_request(format!("invalid JSON body: {e}")))
}

fn ok(value: impl serde::Serialize) -> Res {
    Ok(Json(value).into_response())
}

pub async fn list(State(svc): State<Arc<Service>>, headers: HeaderMap) -> Res {
    admin(&svc, &headers)?;
    ok(json!({ "skills": svc.blocking(|s| s.list()).await? }))
}

/// `GET /skills/{name}`: the `SKILL.md` with its version and file list, or
/// with `?file=` one supporting file. `?version=` pins a version, so a
/// task that started on one version never mixes in another's files.
pub async fn read(
    State(svc): State<Arc<Service>>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Res {
    user(&svc, &headers)?;
    let file = query.get("file").cloned().filter(|f| !f.is_empty());
    if let Some(file) = &file
        && !is_safe_path(file)
    {
        return Err(bad_request("file must be a relative path inside the skill"));
    }
    let version = query.get("version").cloned().filter(|v| !v.is_empty());
    let skill = svc
        .blocking({
            let name = name.clone();
            move |s| s.read(&name, version.as_deref())
        })
        .await?;
    let paths: Vec<&str> = skill.files.iter().map(|f| f.path.as_str()).collect();
    let wanted = file.as_deref().unwrap_or("SKILL.md");
    let Some(found) = skill.files.iter().find(|f| f.path == wanted) else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not-found",
            format!("{name} version {} has no file {wanted}", skill.version),
        ));
    };
    if file.is_some() {
        return ok(json!({
            "name": skill.name,
            "version": skill.version,
            "path": found.path,
            "content": found.content,
        }));
    }
    let others: Vec<&str> = paths.iter().copied().filter(|p| *p != "SKILL.md").collect();
    let note = if others.is_empty() {
        "This skill has no other files.".to_string()
    } else {
        format!(
            "To read another file of this skill, call this tool again with file set to its path and version set to \"{}\", so every file comes from the same version.",
            skill.version
        )
    };
    ok(json!({
        "name": skill.name,
        "version": skill.version,
        "latest": skill.latest,
        "content": found.content,
        "files": others,
        "note": note,
    }))
}

/// `GET /skills/{name}/manifest`: what the gateway needs to list a skill
/// over the MCP Skills extension: its version, its frontmatter verbatim, and
/// every file with its size and SHA-256 digest. `?version=` pins a version.
/// The gateway authorizes it with the same per-skill grant as a read.
pub async fn manifest(
    State(svc): State<Arc<Service>>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Res {
    user(&svc, &headers)?;
    let version = query.get("version").cloned().filter(|v| !v.is_empty());
    let skill = svc
        .blocking({
            let name = name.clone();
            move |s| s.read(&name, version.as_deref())
        })
        .await?;
    let skill_md = skill
        .files
        .iter()
        .find(|f| f.path == "SKILL.md")
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "not-found",
                "the skill has no SKILL.md",
            )
        })?;
    let frontmatter = crate::validate::frontmatter_json(&skill_md.content).ok_or_else(|| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid-skill",
            "the published SKILL.md has no readable frontmatter",
        )
    })?;
    let mut files: Vec<Value> = skill
        .files
        .iter()
        .map(|f| {
            json!({
                "path": f.path,
                "size": f.content.len(),
                "digest": crate::validate::file_digest(&f.content),
            })
        })
        .collect();
    files.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    ok(json!({
        "name": skill.name,
        "version": skill.version,
        "latest": skill.latest,
        "frontmatter": frontmatter,
        "files": files,
    }))
}

pub async fn versions(
    State(svc): State<Arc<Service>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Res {
    admin(&svc, &headers)?;
    ok(json!({ "versions": svc.blocking(move |s| s.versions(&name)).await? }))
}

pub async fn propose(
    State(svc): State<Arc<Service>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Res {
    let who = user(&svc, &headers)?;
    let input: ProposalInput = parse_body(&body)?;
    let proposal = svc.blocking(move |s| s.propose(&who.user, input)).await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "proposal": proposal,
            "note": "Saved as a draft. Nobody else sees it until an administrator publishes it.",
        })),
    )
        .into_response())
}

fn visible(who: &Identity, p: &Proposal) -> bool {
    who.is_admin() || p.author == who.user
}

/// `GET /proposals`: admins see every draft, authors their own.
/// `?status=all` includes published and rejected ones.
pub async fn proposals(
    State(svc): State<Arc<Service>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Res {
    let who = user(&svc, &headers)?;
    let all = query.get("status").is_some_and(|s| s == "all");
    let list = svc.blocking(move |s| s.proposals(all)).await?;
    let list: Vec<_> = list.into_iter().filter(|p| visible(&who, p)).collect();
    ok(json!({ "proposals": list }))
}

pub async fn review(
    State(svc): State<Arc<Service>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Res {
    let who = user(&svc, &headers)?;
    let review = svc.blocking(move |s| s.review(&id)).await?;
    if !visible(&who, &review.proposal) {
        // Same answer as a missing proposal: ids are not disclosed.
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not-found",
            "no such proposal",
        ));
    }
    let mut value = serde_json::to_value(&review).map_err(|e| bad_request(e.to_string()))?;
    if review.suggested_type == Runs::Workspace
        && let Value::Object(map) = &mut value
    {
        map.insert(
            "type_note".into(),
            json!("Suggested workspace: it has scripts or refers to local files or commands. Confirm the type when publishing."),
        );
    }
    if !review.warnings.is_empty()
        && let Value::Object(map) = &mut value
    {
        map.insert(
            "warnings_note".into(),
            json!("Read each warning before publishing: the AI follows these instructions on the user's computer, where Amoeba sees nothing. Publishing needs acknowledge_warnings: true."),
        );
    }
    ok(value)
}

#[derive(Deserialize)]
struct PublishBody {
    runs: Option<String>,
    /// For `sandbox`: each script that may run, with its settings.
    #[serde(default)]
    scripts: std::collections::BTreeMap<String, crate::run::ScriptSettings>,
    /// The admin read the review's warnings; needed when there are any.
    #[serde(default)]
    acknowledge_warnings: bool,
}

pub async fn publish(
    State(svc): State<Arc<Service>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Res {
    let who = admin(&svc, &headers)?;
    let body: PublishBody = parse_body(&body)?;
    let Some(runs) = body.runs.as_deref().and_then(Runs::parse) else {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid",
            "confirm the skill type: runs must be chat, workspace or sandbox",
        ));
    };
    if runs == Runs::Sandbox && svc.runner.is_none() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "refused",
            "sandbox skills are not supported yet: this gateway has no sandbox runner",
        ));
    }
    let scripts = body.scripts;
    let acknowledged = body.acknowledge_warnings;
    let published = svc
        .blocking(move |s| s.publish(&id, &who.user, runs, scripts, acknowledged))
        .await?;
    ok(json!({ "published": published }))
}

#[derive(Deserialize)]
struct RejectBody {
    reason: String,
}

pub async fn reject(
    State(svc): State<Arc<Service>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Res {
    let who = admin(&svc, &headers)?;
    let body: RejectBody = parse_body(&body)?;
    let proposal = svc
        .blocking(move |s| s.reject(&id, &who.user, &body.reason))
        .await?;
    ok(json!({ "proposal": proposal }))
}

pub async fn archive(
    State(svc): State<Arc<Service>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Res {
    let who = admin(&svc, &headers)?;
    svc.blocking({
        let name = name.clone();
        move |s| s.archive(&name, &who.user)
    })
    .await?;
    ok(json!({
        "archived": name,
        "note": "Archiving does not revoke grants made for this skill's required access; review them in Settings.",
    }))
}

#[derive(Deserialize)]
struct RollbackBody {
    version: String,
}

pub async fn rollback(
    State(svc): State<Arc<Service>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Res {
    let who = admin(&svc, &headers)?;
    let body: RollbackBody = parse_body(&body)?;
    let published = svc
        .blocking(move |s| s.rollback(&name, &body.version, &who.user))
        .await?;
    ok(json!({ "published": published }))
}

/// `GET /export`: the whole Git repository as a tar file, history included.
pub async fn export(State(svc): State<Arc<Service>>, headers: HeaderMap) -> Res {
    admin(&svc, &headers)?;
    let Some(path) = svc.repo_path.clone() else {
        return Err(ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "unsupported",
            "this store cannot be exported",
        ));
    };
    let bytes = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
        let mut builder = tar::Builder::new(Vec::new());
        builder.follow_symlinks(false);
        builder.append_dir_all("skills.git", &path)?;
        builder.into_inner()
    })
    .await
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/x-tar"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"skills-git.tar\"",
            ),
        ],
        bytes,
    )
        .into_response())
}

// --- Imported skills (AMOEBA-19) -------------------------------------------

#[derive(Deserialize)]
struct PreviewBody {
    url: String,
    #[serde(default, rename = "ref")]
    git_ref: Option<String>,
    #[serde(default)]
    token_secret: Option<String>,
}

/// `POST /imports/preview`: fetch a repo and list its skills, with the
/// suggested type, scripts and problems of each. Nothing goes live.
pub async fn import_preview(
    State(svc): State<Arc<Service>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Res {
    admin(&svc, &headers)?;
    let b: PreviewBody = parse_body(&body)?;
    let preview = svc
        .git(move |g, cfg| {
            g.import_preview(cfg, &b.url, b.git_ref.as_deref(), b.token_secret.as_deref())
        })
        .await?;
    ok(preview)
}

/// `POST /imports`: copy the previewed commit and publish the chosen
/// skills, each with a confirmed type.
pub async fn import(
    State(svc): State<Arc<Service>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Res {
    let who = admin(&svc, &headers)?;
    let request: crate::import::ImportRequest = parse_body(&body)?;
    let published = svc
        .git(move |g, cfg| g.import(cfg, &who.user, request))
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "published": published,
            "note": "Imported skills have no role grants yet: grant each one in the access grid.",
        })),
    )
        .into_response())
}

pub async fn import_sources(State(svc): State<Arc<Service>>, headers: HeaderMap) -> Res {
    admin(&svc, &headers)?;
    let list = svc.git(|g, _| g.import_sources()).await?;
    ok(json!({ "sources": list }))
}

/// `POST /imports/{id}/sync`: fetch the source again. The old version stays
/// live; the answer is the pending update.
pub async fn import_sync(
    State(svc): State<Arc<Service>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Res {
    admin(&svc, &headers)?;
    ok(svc.git(move |g, cfg| g.sync(cfg, &id)).await?)
}

pub async fn import_pending(
    State(svc): State<Arc<Service>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Res {
    admin(&svc, &headers)?;
    ok(svc.git(move |g, _| g.pending(&id)).await?)
}

#[derive(Deserialize)]
struct UpdateBody {
    skills: std::collections::BTreeMap<String, crate::import::Choice>,
}

/// `POST /imports/{id}/publish`: publish some or all pending updates.
pub async fn import_publish(
    State(svc): State<Arc<Service>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Res {
    let who = admin(&svc, &headers)?;
    let b: UpdateBody = parse_body(&body)?;
    if b.skills.is_empty() {
        return Err(bad_request("choose at least one skill"));
    }
    ok(svc
        .git(move |g, _| g.publish_update(&who.user, &id, &b.skills))
        .await?)
}

/// `GET /imported/{id}/{name}`: like `GET /skills/{name}`. `?file=` may be
/// a link relative to the skill, such as `../to-spec/SKILL.md`.
pub async fn read_imported(
    State(svc): State<Arc<Service>>,
    Path((id, name)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Res {
    user(&svc, &headers)?;
    let file = query.get("file").cloned().filter(|f| !f.is_empty());
    let version = query.get("version").cloned().filter(|v| !v.is_empty());
    let (skill, found) = svc
        .git(move |g, _| g.read_imported(&id, &name, version.as_deref(), file.as_deref()))
        .await?;
    if let Some(found) = found {
        return ok(json!({
            "name": skill.name,
            "version": skill.version,
            "path": found.path,
            "content": found.content,
        }));
    }
    let md = skill
        .files
        .iter()
        .find(|f| f.path == "SKILL.md")
        .map(|f| f.content.clone())
        .unwrap_or_default();
    let others: Vec<&str> = skill
        .files
        .iter()
        .map(|f| f.path.as_str())
        .filter(|p| *p != "SKILL.md")
        .collect();
    ok(json!({
        "name": skill.name,
        "version": skill.version,
        "latest": skill.latest,
        "content": md,
        "files": others,
        "note": format!(
            "To read another file, or a file this skill links to (like ../other/SKILL.md), call this tool again with file set to that path and version set to \"{}\".",
            skill.version
        ),
    }))
}

#[derive(Deserialize)]
struct RollbackImported {
    version: String,
}

pub async fn rollback_imported(
    State(svc): State<Arc<Service>>,
    Path((id, name)): Path<(String, String)>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Res {
    let who = admin(&svc, &headers)?;
    let b: RollbackImported = parse_body(&body)?;
    svc.git(move |g, _| g.rollback_imported(&who.user, &id, &name, &b.version))
        .await?;
    ok(json!({
        "rolled_back": true,
        "note": "Held: later updates to this skill wait until you publish one with release: true.",
    }))
}

// --- Sandboxed scripts (AMOEBA-20) ------------------------------------------

/// `POST /skills/{name}/run/{action}`: runs one approved script of the live
/// version with the JSON body as its input. The answer says how it ended;
/// "ok" means it finished without an error, not that its answer is right.
pub async fn run_script(
    State(svc): State<Arc<Service>>,
    Path((name, action)): Path<(String, String)>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Res {
    use crate::run::{
        MAX_INPUT_BYTES, MAX_OUTPUT_BYTES, Outcome, RunRecord, RunRequest, check_input, cut,
        error_text,
    };
    let who = user(&svc, &headers)?;
    if body.len() > MAX_INPUT_BYTES {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too-large",
            "input is larger than 256 KiB",
        ));
    }
    let input: Value = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        parse_body(&body)?
    };
    let lookup = name.clone();
    let (live, skill) = svc
        .blocking(move |s| {
            let live = s
                .list()?
                .into_iter()
                // Only the company's own skills have approved scripts; an
                // imported skill of the same name is a different skill.
                .find(|p| p.source.is_none() && p.name == lookup)
                .ok_or_else(|| {
                    crate::store::StoreError::NotFound(format!("no published skill {lookup}"))
                })?;
            let skill = s.read(&lookup, Some(&live.version))?;
            Ok((live, skill))
        })
        .await?;
    let Some((path, info)) = live.scripts.iter().find(|(_, i)| i.action == action) else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not-found",
            format!("{name} has no approved script {action}"),
        ));
    };
    check_input(&info.settings.input, &input).map_err(bad_request)?;
    let script = skill
        .files
        .iter()
        .find(|f| &f.path == path)
        .map(|f| f.content.clone())
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not-found", "script is gone"))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let mut record = RunRecord {
        id: uuid::Uuid::new_v4().simple().to_string(),
        user: who.user.clone(),
        skill: name.clone(),
        version: live.version.clone(),
        script: path.clone(),
        script_hash: info.hash.clone(),
        started_at: now,
        duration_ms: None,
        exit_code: None,
        outcome: None,
        note: None,
    };
    let log = |r: &RunRecord, start: bool| {
        if let Some(runs) = &svc.runs {
            let res = if start { runs.start(r) } else { runs.finish(r) };
            if let Err(e) = res {
                tracing::error!("could not record a run: {e}");
            }
        }
    };
    let Some(runner) = svc.runner.clone() else {
        record.outcome = Some(Outcome::Refused);
        record.note = Some("no sandbox runner".into());
        log(&record, false);
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "refused",
            "this gateway cannot run sandboxed scripts yet",
        ));
    };
    log(&record, true);
    let request = RunRequest {
        runtime: info.settings.runtime,
        file_name: path.rsplit('/').next().unwrap_or(path).to_string(),
        script,
        input: serde_json::to_vec(&input).unwrap_or_default(),
        timeout_seconds: info.settings.timeout_seconds,
        memory_mb: info.settings.memory_mb,
    };
    let started = std::time::Instant::now();
    let result = tokio::task::spawn_blocking(move || runner.run(request))
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
    record.duration_ms = Some(started.elapsed().as_millis() as u64);
    record.exit_code = result.exit_code;
    record.outcome = Some(result.outcome);
    log(&record, false);
    let (output, truncated) = cut(&result.stdout, MAX_OUTPUT_BYTES);
    ok(json!({
        "outcome": result.outcome,
        "exit_code": result.exit_code,
        "output": output,
        "output_truncated": truncated,
        "error": error_text(&result.stderr),
        "run": record.id,
    }))
}

/// `GET /runs`: run records for admins, newest first, without input,
/// output or error text.
pub async fn runs(State(svc): State<Arc<Service>>, headers: HeaderMap) -> Res {
    admin(&svc, &headers)?;
    let Some(log) = svc.runs.clone() else {
        return ok(json!({ "runs": [] }));
    };
    let mut records = tokio::task::spawn_blocking(move || log.records())
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
    records.reverse();
    ok(json!({ "runs": records }))
}
