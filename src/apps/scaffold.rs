//! `amoeba-admin new-app <name> --kind mcp|http --lang python|node|rust`:
//! writes a starter app package (amoeba.yaml, Dockerfile, one hello tool or
//! endpoint and its test) from the templates in `library/templates/`.
//!
//! The templates are embedded, so an installed `amoeba-admin` scaffolds
//! without a checkout. Every template file is plain text with the
//! placeholder `__APP_NAME__` (and a few in the README), replaced on write.

// @lat: [[deploy#New-app scaffold]]

use std::path::Path;

/// What the app serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Mcp,
    Http,
}

/// The language the app is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Python,
    Node,
    Rust,
}

impl Kind {
    pub const ALL: [Kind; 2] = [Kind::Mcp, Kind::Http];

    pub fn parse(s: &str) -> Result<Kind, String> {
        match s {
            "mcp" => Ok(Kind::Mcp),
            "http" => Ok(Kind::Http),
            other => Err(format!("--kind must be mcp or http, not '{other}'")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Mcp => "mcp",
            Kind::Http => "http",
        }
    }
}

impl Lang {
    pub const ALL: [Lang; 3] = [Lang::Python, Lang::Node, Lang::Rust];

    pub fn parse(s: &str) -> Result<Lang, String> {
        match s {
            "python" => Ok(Lang::Python),
            "node" => Ok(Lang::Node),
            "rust" => Ok(Lang::Rust),
            other => Err(format!(
                "--lang must be python, node or rust, not '{other}'"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Lang::Python => "python",
            Lang::Node => "node",
            Lang::Rust => "rust",
        }
    }

    /// How to run the generated tests, and the app, from its folder.
    fn commands(self) -> (&'static str, &'static str) {
        match self {
            Lang::Python => ("python -m unittest", "python server.py"),
            Lang::Node => ("npm test", "npm start"),
            Lang::Rust => ("cargo test", "cargo run"),
        }
    }
}

macro_rules! template {
    ($dir:literal, [$($file:literal),+ $(,)?]) => {
        &[$(($file, include_str!(concat!("../../library/templates/", $dir, "/", $file)))),+]
    };
}

type Files = &'static [(&'static str, &'static str)];

/// The language-specific files of one template, as (path, text).
fn template_files(kind: Kind, lang: Lang) -> Files {
    match (kind, lang) {
        (Kind::Mcp, Lang::Python) => {
            template!("python-mcp", ["Dockerfile", "server.py", "test_server.py"])
        }
        (Kind::Http, Lang::Python) => {
            template!("python-http", ["Dockerfile", "server.py", "test_server.py"])
        }
        (Kind::Mcp, Lang::Node) => template!(
            "node-mcp",
            ["Dockerfile", "package.json", "server.js", "server.test.js"]
        ),
        (Kind::Http, Lang::Node) => template!(
            "node-http",
            ["Dockerfile", "package.json", "server.js", "server.test.js"]
        ),
        (Kind::Mcp, Lang::Rust) => template!(
            "rust-mcp",
            [".dockerignore", "Cargo.toml", "Dockerfile", "src/main.rs"]
        ),
        (Kind::Http, Lang::Rust) => template!(
            "rust-http",
            [".dockerignore", "Cargo.toml", "Dockerfile", "src/main.rs"]
        ),
    }
}

const MANIFEST_MCP: &str = include_str!("../../library/templates/shared/amoeba-mcp.yaml");
const MANIFEST_HTTP: &str = include_str!("../../library/templates/shared/amoeba-http.yaml");
const README: &str = include_str!("../../library/templates/shared/README.md");

/// Whether `name` can be an app name: lowercase letters, digits and dashes,
/// starting with a letter, at most 40 characters. The same name is the
/// service, the image tag, the package name and the `mcp:<name>` role.
pub fn validate_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 40
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('-')
        && !name.contains("--")
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "app name '{name}' must be lowercase letters, digits and single dashes, \
             start with a letter and be at most 40 characters"
        ))
    }
}

/// Every file of the package for `name`, as (relative path, contents).
pub fn render(name: &str, kind: Kind, lang: Lang, author: &str) -> Vec<(String, String)> {
    let (test, run) = lang.commands();
    let manifest = match kind {
        Kind::Mcp => MANIFEST_MCP,
        Kind::Http => MANIFEST_HTTP,
    };
    let what = match kind {
        Kind::Mcp => "tools",
        Kind::Http => "routes",
    };
    let fill = |text: &str| {
        text.replace("__APP_NAME__", name)
            .replace("__AUTHOR__", author)
            .replace("__KIND__", kind.as_str())
            .replace("__LANG__", lang.as_str())
            .replace("__TEST_COMMAND__", test)
            .replace("__RUN_COMMAND__", run)
            .replace("__WHAT__", what)
    };
    let mut files = vec![
        ("amoeba.yaml".to_string(), fill(manifest)),
        ("README.md".to_string(), fill(README)),
    ];
    files.extend(
        template_files(kind, lang)
            .iter()
            .map(|(path, text)| (path.to_string(), fill(text))),
    );
    files
}

/// Writes the package into `dir`, which must not exist or be empty.
pub fn write(dir: &Path, files: &[(String, String)]) -> Result<(), String> {
    if dir.exists() {
        let mut entries =
            std::fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
        if entries.next().is_some() {
            return Err(format!(
                "{} already exists and is not empty; pick another --dir",
                dir.display()
            ));
        }
    }
    for (path, text) in files {
        let target = dir.join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        std::fs::write(&target, text)
            .map_err(|e| format!("cannot write {}: {e}", target.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for good in ["csv-to-excel", "a", "tool2"] {
            assert!(validate_name(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "CSV",
            "2fast",
            "a_b",
            "a/b",
            "ends-",
            "a--b",
            &"x".repeat(41),
        ] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
    }

    // @lat: [[deploy#New-app scaffold#Every template passes check-app]]
    #[test]
    fn every_template_passes_check_app() {
        for kind in Kind::ALL {
            for lang in Lang::ALL {
                let files = render("csv-to-excel", kind, lang, "Tester");
                for (path, text) in &files {
                    for placeholder in [
                        "__APP_NAME__",
                        "__AUTHOR__",
                        "__KIND__",
                        "__LANG__",
                        "__TEST_COMMAND__",
                        "__RUN_COMMAND__",
                        "__WHAT__",
                    ] {
                        assert!(
                            !text.contains(placeholder),
                            "{kind:?}/{lang:?} {path} keeps {placeholder}"
                        );
                    }
                }
                let dir = tempfile::tempdir().unwrap();
                let app = dir.path().join("csv-to-excel");
                write(&app, &files).unwrap();
                let report = crate::apps::check::check_package(&app);
                assert!(
                    report.errors.is_empty() && report.warnings.is_empty(),
                    "{kind:?}/{lang:?}: {report:?}"
                );
                let manifest = std::fs::read_to_string(app.join("amoeba.yaml")).unwrap();
                assert!(manifest.contains(&format!("type: {}", kind.as_str())));
                assert!(manifest.contains("mcp:csv-to-excel"));
            }
        }
    }

    // @lat: [[deploy#Deploy to Amoeba skill#References stay in step]]
    #[test]
    fn skill_references_stay_in_step() {
        let root = env!("CARGO_MANIFEST_DIR");
        let skill = format!("{root}/library/skills/deploy-to-amoeba");
        assert_eq!(
            std::fs::read_to_string(format!("{skill}/references/manifest.md")).unwrap(),
            std::fs::read_to_string(format!("{root}/docs/manifest.md")).unwrap(),
            "copy docs/manifest.md to the skill's references/manifest.md"
        );
        let text = std::fs::read_to_string(format!("{skill}/SKILL.md")).unwrap();
        let front = text
            .strip_prefix("---\n")
            .and_then(|t| t.split_once("\n---\n"))
            .map(|(f, _)| f)
            .expect("SKILL.md starts with frontmatter");
        let meta: serde_yaml::Value = serde_yaml::from_str(front).unwrap();
        assert_eq!(meta["name"].as_str(), Some("deploy-to-amoeba"));
        let description = meta["description"].as_str().unwrap();
        assert!(!description.is_empty() && description.len() <= 1024);
        // Every reference the skill names exists.
        for file in [
            "references/manifest.md",
            "references/examples/csv-to-excel-python-mcp.md",
            "references/examples/status-page-node-http.md",
            "references/examples/web-title-rust-mcp.md",
            "references/help/overview.md",
        ] {
            assert!(
                std::path::Path::new(&format!("{skill}/{file}")).is_file(),
                "{file}"
            );
        }
    }

    #[test]
    fn refuses_a_folder_with_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("keep.txt"), "mine").unwrap();
        let files = render("demo", Kind::Http, Lang::Node, "me");
        assert!(write(dir.path(), &files).is_err());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("keep.txt")).unwrap(),
            "mine"
        );
    }
}
