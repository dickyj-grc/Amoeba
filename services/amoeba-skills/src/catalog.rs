//! Access catalog for the gateway: one resource per live skill with one
//! `read` action, so each skill becomes its own hub tool
//! (`amoeba-skills__<name>_read`) granted per role and named in the ledger.
//! Drafts never appear. The description carries a hash of every file, so
//! any edit changes the entry and needs approval again.

use crate::validate::Runs;
use crate::{ApiError, Identity, Service};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use serde_json::{Value, json};
use std::sync::Arc;

/// Starts the tool description of a `workspace` skill, so an AI on web or
/// mobile can tell the user it will not work there.
pub const WORKSPACE_PREFIX: &str = "Needs a local project folder and terminal. ";

pub fn description(
    description: &str,
    triggers: &[String],
    runs: Runs,
    note: Option<&str>,
    hash: &str,
) -> String {
    let mut text = String::new();
    if runs == Runs::Workspace {
        text.push_str(WORKSPACE_PREFIX);
    }
    if let Some(note) = note {
        text.push_str(note);
        text.push(' ');
    }
    text.push_str(description.trim());
    if !triggers.is_empty() {
        text.push_str(" Also: ");
        text.push_str(&triggers.join(", "));
        text.push('.');
    }
    text.push_str(&format!(" [sha256:{hash}]"));
    text
}

fn read_input() -> Value {
    json!({
        "type": "object",
        "properties": {
            "file": { "type": "string", "description": "A supporting file's path, from the files list. Leave out for SKILL.md." },
            "version": { "type": "string", "description": "The version from the first read, so every file comes from one version." },
        },
        "additionalProperties": false,
    })
}

pub async fn get(
    State(svc): State<Arc<Service>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    if svc.identity_key.is_none() {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "the catalog requires a signed gateway identity",
        ));
    }
    let who = Identity::from_request(&svc, &headers)?;
    if !who.is_admin() {
        return Err(ApiError::forbidden(
            "only gateway administrators can read the catalog",
        ));
    }
    let skills = svc.blocking(|s| s.list()).await?;
    let mut resources: Vec<Value> = skills
        .iter()
        .map(|skill| {
            let mut actions = vec![json!({
                "id": "read",
                "operation": format!("skill.{}.read", skill.id),
                "kind": "read",
                "description": description(&skill.description, &skill.triggers, skill.runs, skill.note.as_deref(), &skill.hash),
                "match": { "path": skill.route, "methods": ["GET"] },
                "input": read_input(),
            })];
            // Each approved script is its own action, granted apart from
            // reading the skill.
            for (path, info) in &skill.scripts {
                actions.push(json!({
                    "id": info.action,
                    "operation": format!("skill.{}.{}", skill.name, info.action),
                    "kind": "other",
                    "description": format!(
                        "Runs {path} of the {} skill in Amoeba's sandbox: JSON input in, output back; no network and no files of yours. [sha256:{}]",
                        skill.name, info.hash
                    ),
                    "match": { "path": format!("skills/{}/run/{}", skill.name, info.action), "methods": ["POST"] },
                    "input": info.settings.input,
                }));
            }
            json!({ "id": skill.id, "label": skill.name, "actions": actions })
        })
        .collect();
    resources.push(json!({
        "id": "proposals",
        "label": "Propose a skill",
        "actions": [{
            "id": "propose",
            "operation": "skill.propose",
            "kind": "add",
            "description": "Propose a new company skill, or a revision of one (pass base_version, the version you read). It stays a draft, invisible to others, until an administrator publishes it.",
            "match": { "path": "proposals", "methods": ["POST"] },
            "input": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "base_version": { "type": "string" },
                    "message": { "type": "string" },
                    "files": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": { "path": { "type": "string" }, "content": { "type": "string" } },
                            "required": ["path", "content"],
                        },
                    },
                },
                "required": ["name", "files"],
                "additionalProperties": false,
            },
        }],
    }));
    Ok(Json(json!({ "resources": resources })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_skills_carry_the_warning_and_hash() {
        let d = description(
            "Review a PR",
            &["tinjau kode".into()],
            Runs::Workspace,
            None,
            "ab12",
        );
        assert!(d.starts_with(WORKSPACE_PREFIX));
        assert!(d.ends_with("[sha256:ab12]"));
        assert!(d.contains("tinjau kode"));
        let d = description("Tone", &[], Runs::Chat, None, "cd34");
        assert_eq!(d, "Tone [sha256:cd34]");
        let d = description(
            "TDD",
            &[],
            Runs::Chat,
            Some("Use only when the user asks for it."),
            "ef",
        );
        assert!(d.starts_with("Use only when the user asks for it. TDD"));
    }
}
