//! Checks an app package folder before it is installed or added to the app
//! library: `amoeba-admin check-app <dir>` and `check-app --all`.
//!
//! Errors are what an install, the build or the library test would refuse.
//! Warnings are what a reviewer would ask about: an unpinned image, egress
//! without flow labels, a relaxed sandbox without a comment saying why, and
//! no sample request.

// @lat: [[deploy#App library#Checking a library app]]

use crate::apps::schema::{AppManifest, AppSpec};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// The manifest JSON Schema, as published in `docs/`.
pub const MANIFEST_SCHEMA: &str = include_str!("../../docs/amoeba.schema.json");

/// What a check found. An empty `errors` means the package would install.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Report {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl Report {
    fn error(&mut self, msg: impl Into<String>) {
        self.errors.push(msg.into());
    }
    fn warn(&mut self, msg: impl Into<String>) {
        self.warnings.push(msg.into());
    }
}

#[derive(Debug, Deserialize)]
struct Index {
    apps: Vec<IndexEntry>,
}

#[derive(Debug, Deserialize)]
struct IndexEntry {
    id: String,
    #[serde(default)]
    images: Vec<String>,
    package: String,
}

/// Keys a manifest may use at `node` of the JSON Schema: its `properties`,
/// merged across `oneOf` branches. `None` means any key (a map such as
/// `permissions`).
fn allowed_keys(node: &serde_json::Value) -> Option<Vec<String>> {
    let mut keys: Vec<String> = node
        .get("properties")
        .and_then(|p| p.as_object())
        .map(|p| p.keys().cloned().collect())
        .unwrap_or_default();
    for branch in node
        .get("oneOf")
        .and_then(|b| b.as_array())
        .into_iter()
        .flatten()
    {
        keys.extend(allowed_keys(branch).unwrap_or_default());
    }
    (!keys.is_empty()).then_some(keys)
}

/// Keys in `manifest` that `docs/amoeba.schema.json` does not list, as
/// dotted paths starting at `at`. Only object keys are checked: the Rust
/// types check values when the manifest is parsed.
pub fn schema_problems(
    manifest: &serde_yaml::Value,
    schema: &serde_json::Value,
    at: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    walk_schema(manifest, schema, schema, at, &mut out);
    out
}

fn walk_schema(
    value: &serde_yaml::Value,
    node: &serde_json::Value,
    root: &serde_json::Value,
    at: &str,
    out: &mut Vec<String>,
) {
    let node = match node.get("$ref").and_then(|r| r.as_str()) {
        Some(r) => &root["$defs"][r.trim_start_matches("#/$defs/")],
        None => node,
    };
    let Some(map) = value.as_mapping() else {
        return;
    };
    let Some(allowed) = allowed_keys(node) else {
        // A map of names (permissions, env, secrets): check each value.
        if let Some(item) = node.get("additionalProperties").filter(|a| a.is_object()) {
            for (k, v) in map {
                let key = k.as_str().unwrap_or("?");
                walk_schema(v, item, root, &format!("{at}.{key}"), out);
            }
        }
        return;
    };
    for (key, child) in map {
        let key = key.as_str().unwrap_or_default();
        if !allowed.iter().any(|k| k == key) {
            out.push(format!(
                "{at}.{key} is not in docs/amoeba.schema.json (unknown field, or a new one to document)"
            ));
            continue;
        }
        let mut child_node = node.get("properties").and_then(|p| p.get(key));
        for branch in node
            .get("oneOf")
            .and_then(|b| b.as_array())
            .into_iter()
            .flatten()
        {
            child_node = child_node.or_else(|| branch.get("properties").and_then(|p| p.get(key)));
        }
        if let Some(child_node) = child_node {
            walk_schema(child, child_node, root, &format!("{at}.{key}"), out);
        }
    }
}

/// Why an image reference is not pinned, if it is not: no tag, or
/// `:latest`. A digest counts as pinned.
pub fn unpinned_image(image: &str) -> Option<String> {
    if image.contains('@') || image.contains("${") {
        return None;
    }
    let last = image.rsplit('/').next().unwrap_or(image);
    match last.rsplit_once(':') {
        Some((_, "latest")) => Some(format!(
            "image {image} uses :latest; pin a version tag or a digest if the project publishes one"
        )),
        Some(_) => None,
        None => Some(format!(
            "image {image} has no tag, so Docker pulls :latest; pin a version tag or a digest"
        )),
    }
}

/// Whether the manifest line setting `key: value` is explained by a YAML
/// comment: on the line itself, or above it within its block (a comment
/// above `sandbox:` counts).
pub fn has_comment_for(text: &str, key: &str, value: &str) -> bool {
    let lines: Vec<&str> = text.lines().collect();
    let Some(at) = lines.iter().position(|l| {
        let t = l.trim();
        t.strip_prefix(key)
            .and_then(|r| r.trim_start().strip_prefix(':'))
            .map(|r| r.split('#').next().unwrap_or("").trim() == value)
            .unwrap_or(false)
    }) else {
        return false;
    };
    if lines[at].contains(" #") {
        return true;
    }
    for line in lines[..at].iter().rev() {
        let t = line.trim();
        if t.starts_with('#') {
            return true;
        }
        if t.is_empty() {
            return false;
        }
        // A top-level key other than the block's own header ends the search.
        let top_level = !line.starts_with(' ') && !line.starts_with('\t');
        if top_level && !t.starts_with("sandbox:") {
            return false;
        }
    }
    false
}

/// Images a compose file names, from `services.*.image`.
fn compose_images(text: &str) -> Vec<String> {
    let Ok(doc) = serde_yaml::from_str::<serde_yaml::Value>(text) else {
        return Vec::new();
    };
    doc.get("services")
        .and_then(|s| s.as_mapping())
        .into_iter()
        .flatten()
        .filter_map(|(_, svc)| svc.get("image")?.as_str().map(str::to_string))
        .collect()
}

/// Checks one manifest's text: it parses, passes install validation and
/// the schema, plus the warnings. `dir` is the package folder, for seed
/// folders and the compose file.
pub fn check_manifest(text: &str, dir: &Path) -> (Report, Option<AppManifest>) {
    let mut r = Report::default();
    let value: serde_yaml::Value = match serde_yaml::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            r.error(format!("amoeba.yaml is not valid YAML: {e}"));
            return (r, None);
        }
    };
    let schema: serde_json::Value =
        serde_json::from_str(MANIFEST_SCHEMA).expect("docs/amoeba.schema.json is valid JSON");
    for p in schema_problems(&value, &schema, "amoeba.yaml") {
        r.error(p);
    }
    let manifest: AppManifest = match serde_yaml::from_value(value) {
        Ok(m) => m,
        Err(e) => {
            r.error(format!("amoeba.yaml does not parse as a manifest: {e}"));
            return (r, None);
        }
    };
    if let Err(e) = crate::apps::manager::validate_manifest(&manifest) {
        r.error(format!("install would refuse it: {e}"));
    }

    // Seed folders are read at install exactly like this.
    for entry in &manifest.files {
        if let Some(seed) = &entry.seed {
            let mount = entry.to_mount();
            match crate::apps::files::seed_files(&dir.join(seed), crate::apps::files::limit(&mount))
            {
                Ok(files) if files.is_empty() => {
                    r.error(format!("files seed '{seed}' is empty"));
                }
                Ok(_) => {}
                Err(e) => r.error(e),
            }
        }
    }

    match &manifest.app {
        AppSpec::Image { image, .. } => {
            if let Some(w) = unpinned_image(image) {
                r.warn(w);
            }
        }
        AppSpec::Compose { compose_file, .. } => {
            let path = dir.join(compose_file);
            match std::fs::read_to_string(&path) {
                Ok(compose) => {
                    if let Err(e) =
                        crate::lifecycle::sandbox::check_compose(&compose, manifest.service_name())
                    {
                        r.error(format!("{compose_file}: install would refuse it: {e}"));
                    }
                    for image in compose_images(&compose) {
                        if let Some(w) = unpinned_image(&image) {
                            r.warn(format!("{compose_file}: {w}"));
                        }
                    }
                }
                Err(_) => r.error(format!(
                    "app.type is compose but {compose_file} is not in the package"
                )),
            }
        }
    }

    let sandbox = manifest.sandbox.clone().unwrap_or_default();
    if sandbox.egress && manifest.flow.is_none() {
        r.warn(
            "sandbox.egress is on but there is no flow block; say what the app reads and \
             sends out (flow: {} if neither), so the flow guard labels it on purpose",
        );
    }
    if !sandbox.read_only_root && !has_comment_for(text, "read_only_root", "false") {
        r.warn("read_only_root: false has no YAML comment saying why the app needs it");
    }
    if sandbox.run_as_root && !has_comment_for(text, "run_as_root", "true") {
        r.warn("run_as_root: true has no YAML comment saying why the app needs it");
    }
    match &manifest.interface {
        Some(i) if i.r#try.is_none() => {
            r.warn("interface has no try request, so the console and CI cannot test the app")
        }
        _ => {}
    }
    (r, Some(manifest))
}

/// Folders under `library/` that hold something other than app packages:
/// agent skills and the `new-app` templates.
pub const NON_APP_FOLDERS: &[&str] = &["skills", "templates"];

/// The folder holding `library/index.json` at or above `dir`.
pub fn find_repo_root(dir: &Path) -> Option<PathBuf> {
    let dir = dir.canonicalize().ok()?;
    dir.ancestors()
        .find(|d| d.join("library/index.json").is_file())
        .map(Path::to_path_buf)
}

fn read_index(root: &Path) -> Result<Vec<IndexEntry>, String> {
    let text = std::fs::read_to_string(root.join("library/index.json"))
        .map_err(|e| format!("cannot read library/index.json: {e}"))?;
    serde_json::from_str::<Index>(&text)
        .map(|i| i.apps)
        .map_err(|e| format!("library/index.json: {e}"))
}

/// The package path as the index writes it, e.g. `library/it-tools`.
fn package_path(root: &Path, dir: &Path) -> Option<String> {
    let dir = dir.canonicalize().ok()?;
    let rel = dir.strip_prefix(root).ok()?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

/// Checks a package folder. In this repository it also checks the index
/// entry; for a folder under `library/` that entry is required.
pub fn check_package(dir: &Path) -> Report {
    let text = match std::fs::read_to_string(dir.join("amoeba.yaml")) {
        Ok(t) => t,
        Err(e) => {
            let mut r = Report::default();
            r.error(format!("cannot read {}/amoeba.yaml: {e}", dir.display()));
            return r;
        }
    };
    let (mut r, manifest) = check_manifest(&text, dir);
    let Some(root) = find_repo_root(dir) else {
        return r;
    };
    let Some(package) = package_path(&root, dir) else {
        return r;
    };
    let index = match read_index(&root) {
        Ok(i) => i,
        Err(e) => {
            r.error(e);
            return r;
        }
    };
    match index.iter().find(|e| e.package == package) {
        Some(entry) => check_index_entry(&mut r, entry, &package, manifest.as_ref()),
        None if package.starts_with("library/") => r.error(format!(
            "library/index.json has no entry with \"package\": \"{package}\""
        )),
        None => {}
    }
    r
}

fn check_index_entry(
    r: &mut Report,
    entry: &IndexEntry,
    package: &str,
    manifest: Option<&AppManifest>,
) {
    let folder = package.rsplit('/').next().unwrap_or(package);
    if entry.id != folder {
        r.error(format!(
            "index id '{}' does not match the folder name '{folder}'",
            entry.id
        ));
    }
    let Some(m) = manifest else {
        return;
    };
    if m.name.chars().any(|c| c.is_ascii_uppercase()) {
        r.error(format!(
            "name '{}' must be lowercase for the App library",
            m.name
        ));
    }
    if m.interface.is_none() {
        r.error("library apps need an interface block (type, path, summary, try)");
    }
    match &m.app {
        AppSpec::Image { image, .. } => {
            if !entry.images.iter().any(|i| image.starts_with(i.as_str())) {
                r.error(format!(
                    "image {image} is not listed in the index entry's images (name without tag)"
                ));
            }
        }
        // build.rs bundles only compose.yaml.
        AppSpec::Compose { compose_file, .. } if compose_file != "compose.yaml" => {
            r.error(format!(
                "library compose apps must name their file compose.yaml, not {compose_file}"
            ));
        }
        AppSpec::Compose { .. } => {}
    }
}

/// Checks every package the index lists, and that every folder under
/// `library/` is listed and every id is unique. Returns the per-package
/// reports and problems with the library as a whole.
pub fn check_all(root: &Path) -> (Vec<(String, Report)>, Vec<String>) {
    let mut global = Vec::new();
    let index = match read_index(root) {
        Ok(i) => i,
        Err(e) => return (Vec::new(), vec![e]),
    };
    let mut seen = std::collections::HashSet::new();
    for e in &index {
        if !seen.insert(e.id.as_str()) {
            global.push(format!("library/index.json lists id '{}' twice", e.id));
        }
    }
    if let Ok(dirs) = std::fs::read_dir(root.join("library")) {
        let mut dirs: Vec<_> = dirs
            .flatten()
            .filter(|d| d.path().is_dir())
            .filter(|d| !NON_APP_FOLDERS.contains(&d.file_name().to_string_lossy().as_ref()))
            .collect();
        dirs.sort_by_key(|d| d.file_name());
        for d in dirs {
            let package = format!("library/{}", d.file_name().to_string_lossy());
            if !index.iter().any(|e| e.package == package) {
                global.push(format!("{package} is not in library/index.json"));
            }
        }
    }
    let reports = index
        .iter()
        .map(|e| {
            let dir = root.join(&e.package);
            let r = if dir.is_dir() {
                check_package(&dir)
            } else {
                Report {
                    errors: vec![format!("package folder {} does not exist", e.package)],
                    warnings: Vec::new(),
                }
            };
            (e.package.clone(), r)
        })
        .collect();
    (reports, global)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "api_version: v1
name: demo
app:
  type: image
  image: ghcr.io/me/demo:1.2
placement:
  port: 8080
permissions:
  read: [admin]
interface:
  type: http
  path: /
  summary: Demo.
  try:
    method: GET
    path: /
";

    fn tmp_package(manifest: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("amoeba.yaml"), manifest).unwrap();
        dir
    }

    // @lat: [[deploy#App library#Checking a library app#Errors]]
    #[test]
    fn errors_for_what_install_or_schema_would_refuse() {
        let dir = tmp_package(GOOD);
        assert_eq!(check_package(dir.path()), Report::default());

        let bad_port = GOOD.replace("port: 8080", "port: 0");
        let (r, _) = check_manifest(&bad_port, dir.path());
        assert!(
            r.errors.iter().any(|e| e.contains("placement.port")),
            "{r:?}"
        );

        let unknown = format!("{GOOD}colour: blue\n");
        let (r, _) = check_manifest(&unknown, dir.path());
        assert!(
            r.errors.iter().any(|e| e.contains("amoeba.yaml.colour")),
            "{r:?}"
        );

        let seed = GOOD.replace(
            "interface:",
            "files:\n  - mount: /scripts\n    seed: scripts\ninterface:",
        );
        let (r, _) = check_manifest(&seed, dir.path());
        assert!(r.errors.iter().any(|e| e.contains("seed")), "{r:?}");
        std::fs::create_dir(dir.path().join("scripts")).unwrap();
        std::fs::write(dir.path().join("scripts/run.sh"), "echo hi").unwrap();
        let (r, _) = check_manifest(&seed, dir.path());
        assert!(r.errors.is_empty(), "{r:?}");

        let compose = "api_version: v1\nname: stack\napp:\n  type: compose\n  compose_file: compose.yaml\nplacement:\n  port: 80\n";
        let (r, _) = check_manifest(compose, dir.path());
        assert!(r.errors.iter().any(|e| e.contains("compose.yaml")), "{r:?}");

        // The install's own check of the compose file.
        let host = "services: {web: {image: \"a:1\", privileged: true}}";
        std::fs::write(dir.path().join("compose.yaml"), host).unwrap();
        let (r, _) = check_manifest(compose, dir.path());
        assert!(
            r.errors.iter().any(|e| e.contains("'web': privileged")),
            "{r:?}"
        );

        let (r, _) = check_manifest("name: [", dir.path());
        assert!(r.errors[0].contains("not valid YAML"));
    }

    // @lat: [[deploy#App library#Checking a library app#Warnings]]
    #[test]
    fn warns_about_what_a_reviewer_would_ask() {
        let dir = tmp_package(GOOD);
        let latest = GOOD.replace(":1.2", ":latest");
        let (r, _) = check_manifest(&latest, dir.path());
        assert!(r.errors.is_empty());
        assert!(r.warnings[0].contains(":latest"), "{r:?}");
        assert!(unpinned_image("redis").is_some());
        assert!(unpinned_image("localhost:5000/redis").is_some());
        assert!(unpinned_image("localhost:5000/redis:7").is_none());
        assert!(unpinned_image("redis@sha256:abc").is_none());

        let relaxed = format!(
            "{GOOD}sandbox:\n  egress: true\n  read_only_root: false\n  run_as_root: true\n"
        );
        let (r, _) = check_manifest(&relaxed, dir.path());
        assert_eq!(r.warnings.len(), 3, "{r:?}");
        assert!(r.warnings.iter().any(|w| w.contains("flow")));

        let explained = format!(
            "{GOOD}# The app writes its cache under /root, so it keeps root.\nsandbox:\n  egress: true\n  read_only_root: false\n  run_as_root: true # needs /root\nflow: {{}}\n"
        );
        let (r, _) = check_manifest(&explained, dir.path());
        assert!(r.warnings.is_empty(), "{r:?}");

        let no_try = GOOD.replace("  try:\n    method: GET\n    path: /\n", "");
        let (r, _) = check_manifest(&no_try, dir.path());
        assert!(r.warnings.iter().any(|w| w.contains("try")), "{r:?}");
    }

    // @lat: [[deploy#App library#Checking a library app#Whole library]]
    #[test]
    fn every_library_app_passes_the_checker() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (reports, global) = check_all(root);
        assert!(global.is_empty(), "{global:?}");
        assert!(!reports.is_empty());
        for (package, r) in &reports {
            assert!(r.errors.is_empty(), "{package}: {:?}", r.errors);
        }
    }

    // @lat: [[deploy#App library#Checking a library app#Index entry]]
    #[test]
    fn a_library_folder_needs_a_matching_index_entry() {
        let root = tempfile::tempdir().unwrap();
        let lib = root.path().join("library");
        for app in ["demo", "stray"] {
            std::fs::create_dir_all(lib.join(app)).unwrap();
            std::fs::write(lib.join(app).join("amoeba.yaml"), GOOD).unwrap();
        }
        std::fs::write(
            lib.join("index.json"),
            r#"{"version":1,"apps":[{"id":"demo","title":"D","summary":"S","images":["ghcr.io/me/demo"],"package":"library/demo"}]}"#,
        )
        .unwrap();
        assert_eq!(check_package(&lib.join("demo")), Report::default());

        let r = check_package(&lib.join("stray"));
        assert!(r.errors[0].contains("no entry"), "{r:?}");
        let (_, global) = check_all(root.path());
        assert_eq!(global, ["library/stray is not in library/index.json"]);

        std::fs::write(
            lib.join("index.json"),
            r#"{"version":1,"apps":[{"id":"other","title":"D","summary":"S","images":["nginx"],"package":"library/demo"}]}"#,
        )
        .unwrap();
        let r = check_package(&lib.join("demo"));
        assert!(r.errors.iter().any(|e| e.contains("folder name")), "{r:?}");
        assert!(r.errors.iter().any(|e| e.contains("not listed")), "{r:?}");
    }
}
