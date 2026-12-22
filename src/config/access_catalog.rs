//! Suggestions for the access editor. The proxy authorizes from service rules,
//! never from these suggestions.

use super::schema::OperationRule;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum CatalogSource {
    Static {
        resources: Vec<CatalogResource>,
    },
    Endpoint {
        path: String,
    },
    Mcp,
    Query {
        request: CatalogQuery,
        items: String,
        resource: ResourceTemplate,
        actions: Vec<CatalogAction>,
    },
    Openapi {
        path: Option<String>,
        spec: Option<Value>,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CatalogQuery {
    pub method: QueryMethod,
    pub path: String,
    pub body: Option<Value>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub enum QueryMethod {
    #[serde(rename = "GET")]
    Get,
    #[serde(rename = "POST")]
    Post,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ResourceTemplate {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CatalogDocument {
    pub resources: Vec<CatalogResource>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CatalogResource {
    pub id: String,
    pub label: String,
    pub actions: Vec<CatalogAction>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CatalogAction {
    pub id: String,
    pub operation: String,
    pub kind: ActionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Value>,
    #[serde(rename = "match", default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<PathMatch>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Read,
    Add,
    Update,
    Delete,
    Other,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PathMatch {
    pub path: String,
    #[serde(default)]
    pub methods: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogGrant {
    /// Absent for an administrator-defined custom action.
    pub resource: Option<String>,
    pub action: CatalogAction,
    pub expected_roles: Vec<String>,
    pub roles: Vec<String>,
}

impl CatalogAction {
    pub(crate) fn path_rule(&self) -> Option<OperationRule> {
        let matcher = self.matcher.as_ref()?;
        Some(OperationRule {
            operation: self.operation.clone(),
            match_type: "path".into(),
            values: matcher
                .methods
                .iter()
                .map(|method| method.to_ascii_uppercase())
                .collect(),
            path: Some(matcher.path.trim_matches('/').to_string()),
        })
    }
}

/// Appends a suggestion without changing first-match precedence or expanding
/// the paths already covered by grants for an existing operation.
pub(crate) fn add_path_rule(
    rules: &mut Vec<OperationRule>,
    rule: OperationRule,
) -> Result<(), String> {
    let candidate = rule
        .path
        .as_deref()
        .ok_or("Catalog rule must have a path")?;
    if rule.match_type != "path" {
        return Err("Catalog rules must match a path".into());
    }
    // A concrete catalog action can be covered by an earlier explicitly
    // configured template. Do not append a duplicate/shadowed rule.
    if !candidate.contains(['{', '}', '*'])
        && !rule.values.is_empty()
        && rule.values.iter().all(|method| {
            use crate::routing::operation::{resolve_rule_name, rule_matches};
            rules
                .iter()
                .find(|existing| rule_matches(existing, method, candidate))
                .is_some_and(|existing| {
                    existing.operation.contains('{')
                        && resolve_rule_name(existing, candidate).as_deref()
                            == Some(rule.operation.as_str())
                })
        })
    {
        return Ok(());
    }
    let mut present = false;
    for existing in rules.iter() {
        let same_methods = existing.values.len() == rule.values.len()
            && existing
                .values
                .iter()
                .all(|a| rule.values.iter().any(|b| a.eq_ignore_ascii_case(b)));
        if existing.operation == rule.operation
            && same_methods
            && existing.match_type == "path"
            && existing
                .path
                .as_deref()
                .is_some_and(|path| path.trim_matches('/') == candidate)
        {
            present = true;
            continue;
        }
        let methods_overlap = existing.values.is_empty()
            || rule.values.is_empty()
            || existing
                .values
                .iter()
                .any(|a| rule.values.iter().any(|b| a.eq_ignore_ascii_case(b)));
        let paths_overlap = existing.match_type != "path"
            || existing
                .path
                .as_deref()
                .is_some_and(|path| paths_can_overlap(path, candidate));
        if existing.operation == rule.operation || (methods_overlap && paths_overlap) {
            return Err(format!(
                "Catalog action '{}' overlaps an existing rule or shares its operation name ('{}')",
                rule.operation, existing.operation
            ));
        }
    }
    if !present {
        rules.push(rule);
    }
    Ok(())
}

fn paths_can_overlap(left: &str, right: &str) -> bool {
    fn wildcard(segment: &str) -> bool {
        segment == "*" || (segment.starts_with('{') && segment.ends_with('}'))
    }
    let mut left = left.split('/').filter(|segment| !segment.is_empty());
    let mut right = right.split('/').filter(|segment| !segment.is_empty());
    loop {
        match (left.next(), right.next()) {
            (Some("**"), _) | (_, Some("**")) | (None, None) => return true,
            (Some(a), Some(b)) if a == b || wildcard(a) || wildcard(b) => {}
            _ => return false,
        }
    }
}

impl CatalogSource {
    pub(crate) fn validate(&self, service: &str) -> Result<(), String> {
        match self {
            Self::Static { resources } => validate_resources(service, resources),
            Self::Mcp => Ok(()),
            Self::Endpoint { path } => validate_source_path(path),
            Self::Query {
                request,
                items,
                resource,
                actions,
            } => {
                validate_source_path(&request.path)?;
                if request.method == QueryMethod::Get && request.body.is_some()
                    || request
                        .body
                        .as_ref()
                        .is_some_and(|body| !body.is_object() || body.to_string().len() > 32 * 1024)
                {
                    return Err(
                        "Catalog query requires a bounded JSON object for POST and no body for GET"
                            .into(),
                    );
                }
                let _ = query_fields(items)?;
                if actions.is_empty() || actions.len() > 64 {
                    return Err("Catalog query must define 1–64 action templates".into());
                }
                let representative = Value::Object(query_template_keys(resource, actions)?);
                Self::Query {
                    request: request.clone(),
                    items: "$[*]".into(),
                    resource: resource.clone(),
                    actions: actions.clone(),
                }
                .map_query(service, &Value::Array(vec![representative]))?;
                Ok(())
            }
            Self::Openapi {
                path: Some(path),
                spec: None,
            } => validate_source_path(path),
            Self::Openapi {
                path: None,
                spec: Some(spec),
            } => openapi_resources(service, spec).map(|_| ()),
            Self::Openapi { .. } => {
                Err("OpenAPI catalog requires exactly one of path or bundled spec".into())
            }
        }
    }

    pub(crate) fn map_query(
        &self,
        service: &str,
        body: &Value,
    ) -> Result<Vec<CatalogResource>, String> {
        let Self::Query {
            items,
            resource,
            actions,
            ..
        } = self
        else {
            return Err("Not a catalog query".into());
        };
        let list = query_fields(items)?.fold(Some(body), |data, field| {
            data.and_then(|value| value.get(field))
        });
        let rows = list
            .and_then(Value::as_array)
            .ok_or("Catalog query did not return an array at items")?;
        if rows.len() > 512 || rows.len() * actions.len() > 4096 {
            return Err("Catalog query returned too many actions".into());
        }
        let mut resources = Vec::with_capacity(rows.len());
        for row in rows {
            let identifier = |field: &str| {
                row.get(field)
                    .and_then(Value::as_str)
                    .filter(|value| safe_identifier(value))
            };
            let label = |field: &str| row.get(field).and_then(Value::as_str);
            let mut rendered = Vec::with_capacity(actions.len());
            for action in actions {
                let mut action = action.clone();
                action.id = render(&action.id, identifier)?;
                action.operation = render(&action.operation, identifier)?;
                if let Some(matcher) = &mut action.matcher {
                    matcher.path = render(&matcher.path, identifier)?;
                }
                if let Some(description) = &mut action.description {
                    *description = render(description, label)?;
                }
                rendered.push(action);
            }
            resources.push(CatalogResource {
                id: render(&resource.id, identifier)?,
                label: render(&resource.label, label)?,
                actions: rendered,
            });
        }
        validate_resources(service, &resources)?;
        Ok(resources)
    }
}

fn validate_source_path(path: &str) -> Result<(), String> {
    let relative = path.strip_prefix('/').unwrap_or(path);
    if relative.len() > 256 || !relative.split('/').all(safe_identifier) {
        return Err("Catalog source requires an app-relative path".into());
    }
    Ok(())
}

fn safe_identifier(value: &str) -> bool {
    !value.is_empty()
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

fn query_fields(items: &str) -> Result<impl Iterator<Item = &str>, String> {
    let fields = items
        .strip_suffix("[*]")
        .and_then(|path| path.strip_prefix('$'))
        .ok_or("Catalog items must use $[*] or $.field[*]")?;
    if !fields.is_empty()
        && (!fields.starts_with('.') || !fields[1..].split('.').all(safe_identifier))
    {
        return Err("Invalid catalog items path".into());
    }
    Ok(fields.split('.').filter(|part| !part.is_empty()))
}

fn render<'a>(
    mut template: &str,
    mut value: impl FnMut(&str) -> Option<&'a str>,
) -> Result<String, String> {
    let mut result = String::new();
    while let Some((before, rest)) = template.split_once('{') {
        let (key, after) = rest.split_once('}').ok_or("Unclosed catalog placeholder")?;
        if before.contains('}') || !safe_identifier(key) {
            return Err("Invalid catalog placeholder".into());
        }
        result.push_str(before);
        result.push_str(
            value(key).ok_or_else(|| format!("Missing or unsafe catalog field '{key}'"))?,
        );
        template = after;
    }
    if template.contains('}') {
        return Err("Invalid catalog template".into());
    }
    result.push_str(template);
    Ok(result)
}

fn query_template_keys(
    resource: &ResourceTemplate,
    actions: &[CatalogAction],
) -> Result<serde_json::Map<String, Value>, String> {
    let mut keys = serde_json::Map::new();
    let mut collect = |template: &str| {
        render(template, |key| {
            keys.insert(key.to_string(), Value::String("fixture".into()));
            Some("fixture")
        })
    };
    collect(&resource.id)?;
    collect(&resource.label)?;
    for action in actions {
        collect(&action.id)?;
        collect(&action.operation)?;
        if let Some(matcher) = &action.matcher {
            collect(&matcher.path)?;
        }
        if let Some(description) = &action.description {
            collect(description)?;
        }
    }
    Ok(keys)
}

pub(crate) fn openapi_resources(
    service: &str,
    spec: &Value,
) -> Result<Vec<CatalogResource>, String> {
    if !spec["openapi"]
        .as_str()
        .is_some_and(|version| version.starts_with("3."))
        || spec.to_string().len() > 256 * 1024
    {
        return Err("A bounded OpenAPI 3 document is required".into());
    }
    let paths = spec["paths"]
        .as_object()
        .ok_or("OpenAPI document has no paths object")?;
    if paths.len() > 512 {
        return Err("OpenAPI document has too many paths".into());
    }
    let mut resources = Vec::with_capacity(paths.len());
    for (path, item) in paths {
        let subpath = path
            .strip_prefix('/')
            .ok_or("OpenAPI paths must be absolute within the service")?;
        if !subpath.split('/').all(|segment| {
            safe_identifier(segment)
                || segment
                    .strip_prefix('{')
                    .and_then(|key| key.strip_suffix('}'))
                    .is_some_and(safe_identifier)
        }) {
            return Err("Invalid OpenAPI operation path".into());
        }
        let mut actions = Vec::new();
        for (method, kind) in [
            ("get", ActionKind::Read),
            ("head", ActionKind::Read),
            ("post", ActionKind::Add),
            ("put", ActionKind::Update),
            ("patch", ActionKind::Update),
            ("delete", ActionKind::Delete),
            ("options", ActionKind::Other),
        ] {
            let Some(details) = item.get(method).and_then(Value::as_object) else {
                continue;
            };
            let operation = details
                .get("operationId")
                .and_then(Value::as_str)
                .filter(|id| safe_identifier(id))
                .map(str::to_string)
                .unwrap_or_else(|| format!("openapi.{method}.{subpath}").replace(['{', '}'], ""));
            actions.push(CatalogAction {
                id: method.to_string(),
                operation,
                kind,
                description: details
                    .get("summary")
                    .or(details.get("description"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                input: details
                    .get("requestBody")
                    .and_then(|body| body.pointer("/content/application~1json/schema"))
                    .filter(|value| value.is_object())
                    .cloned(),
                matcher: Some(PathMatch {
                    path: subpath.to_string(),
                    methods: vec![method.to_uppercase()],
                }),
            });
        }
        if !actions.is_empty() {
            resources.push(CatalogResource {
                id: path.clone(),
                label: path.clone(),
                actions,
            });
        }
    }
    validate_resources(service, &resources)?;
    Ok(resources)
}

pub(crate) fn mcp_resources(
    name: &str,
    pins: Option<&super::schema::ToolPins>,
    indexed: Vec<crate::apps::hub::IndexedTool>,
) -> Vec<CatalogResource> {
    let Some(pins) = pins else { return Vec::new() };
    let actions = indexed
        .into_iter()
        .filter(|tool| {
            crate::apps::tools::is_approved(pins, &tool.name)
                && pins.approved.get(&tool.name) == Some(&tool.fingerprint)
        })
        .map(|tool| CatalogAction {
            operation: format!("tool:{}", tool.name),
            id: tool.name,
            kind: ActionKind::Other,
            description: Some(tool.description).filter(|value| !value.is_empty()),
            input: Some(tool.input_schema).filter(|value| value.is_object()),
            matcher: None,
        })
        .collect();
    vec![CatalogResource {
        id: name.to_string(),
        label: name.to_string(),
        actions,
    }]
}

pub(crate) fn validate_resources(
    service: &str,
    resources: &[CatalogResource],
) -> Result<(), String> {
    let mut ids = HashSet::new();
    for resource in resources {
        if resource.id.trim().is_empty() || !ids.insert(&resource.id) {
            return Err(format!(
                "service '{service}': empty or duplicate catalog resource id"
            ));
        }
        let mut actions = HashSet::new();
        for action in &resource.actions {
            if action.id.trim().is_empty() || !actions.insert(&action.id) {
                return Err(format!(
                    "service '{service}': empty or duplicate catalog action id in '{}'",
                    resource.id
                ));
            }
            if action.operation.trim().is_empty() {
                return Err(format!("service '{service}': empty catalog operation"));
            }
            if let Some(matcher) = &action.matcher {
                if matcher.path.trim().is_empty()
                    || matcher
                        .methods
                        .iter()
                        .any(|method| axum::http::Method::from_bytes(method.as_bytes()).is_err())
                {
                    return Err(format!(
                        "service '{service}': invalid catalog path or method"
                    ));
                }
                let rule = action.path_rule().expect("match is present");
                crate::routing::operation::validate_operation_rules(service, &[rule])?;
            }
        }
    }
    Ok(())
}

/// Operation names the gateway derives from the HTTP method (`read`, `add`,
/// `update`, `delete`) or keeps for MCP tools (`tool:`). A catalog path rule
/// may not use them: the grant would edit method-wide access instead.
pub(crate) fn reserved_operation(operation: &str) -> bool {
    matches!(operation, "read" | "add" | "update" | "delete") || operation.starts_with("tool:")
}

/// A suggestion the editor must not offer as a grant, and why.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CatalogDiagnostic {
    pub resource: String,
    pub action: String,
    pub operation: String,
    pub methods: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub reason: String,
    /// A dedicated name an admin could use for a custom action. Informational:
    /// the gateway never applies it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

/// Suggestions that cannot be granted as offered: a path-bound action using a
/// reserved name, and every action of an operation bound to more than one
/// path or method set, since one permission would show as granted on paths
/// it does not cover. Shared operations without a matcher, or with the same
/// matcher, stay valid.
pub(crate) fn catalog_diagnostics(resources: &[CatalogResource]) -> Vec<CatalogDiagnostic> {
    use std::collections::{BTreeMap, BTreeSet};
    let key = |matcher: &PathMatch| {
        let mut methods: Vec<String> = matcher
            .methods
            .iter()
            .map(|method| method.to_ascii_uppercase())
            .collect();
        methods.sort();
        methods.dedup();
        (matcher.path.trim_matches('/').to_string(), methods)
    };
    let mut bound: BTreeMap<&str, BTreeSet<(String, Vec<String>)>> = BTreeMap::new();
    for action in resources.iter().flat_map(|resource| &resource.actions) {
        if let Some(matcher) = &action.matcher {
            bound
                .entry(action.operation.as_str())
                .or_default()
                .insert(key(matcher));
        }
    }
    let mut diagnostics = Vec::new();
    for resource in resources {
        for action in &resource.actions {
            let targets = bound.get(action.operation.as_str());
            let reason = if action.matcher.is_some() && reserved_operation(&action.operation) {
                format!(
                    "'{}' is reserved for method-wide access and cannot name a path rule",
                    action.operation
                )
            } else if let Some(targets) = targets.filter(|targets| targets.len() > 1) {
                let others: Vec<String> = targets
                    .iter()
                    .filter(|target| action.matcher.as_ref().map(key).as_ref() != Some(*target))
                    .map(|(path, methods)| format!("{} {path}", methods.join(",")))
                    .collect();
                format!(
                    "operation '{}' is also bound to {}; one operation name must identify one path rule",
                    action.operation,
                    others.join("; ")
                )
            } else {
                continue;
            };
            let (methods, path) = action
                .matcher
                .as_ref()
                .map(|matcher| {
                    let (path, methods) = key(matcher);
                    (methods, Some(path))
                })
                .unwrap_or_default();
            let suggestion = path.as_ref().map(|path| {
                let path = path.replace(['{', '}'], "").replace('/', ".");
                format!("{}.{}", methods.join("-").to_ascii_lowercase(), path)
            });
            diagnostics.push(CatalogDiagnostic {
                resource: resource.id.clone(),
                action: action.id.clone(),
                operation: action.operation.clone(),
                methods,
                path,
                reason,
                suggestion,
            });
        }
    }
    diagnostics
}

/// The suggestions without those `catalog_diagnostics` reports.
pub(crate) fn without_invalid(
    resources: &[CatalogResource],
    invalid: &[CatalogDiagnostic],
) -> Vec<CatalogResource> {
    resources
        .iter()
        .map(|resource| CatalogResource {
            actions: resource
                .actions
                .iter()
                .filter(|action| {
                    !invalid
                        .iter()
                        .any(|item| item.resource == resource.id && item.action == action.id)
                })
                .cloned()
                .collect(),
            ..resource.clone()
        })
        .collect()
}
