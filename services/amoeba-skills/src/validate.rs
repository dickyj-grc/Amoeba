//! What a skill folder must look like before it can be proposed: a
//! `SKILL.md` with standard frontmatter, Amoeba's optional fields under
//! `metadata`, safe relative paths, text files only, and size limits.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Largest single file in a skill.
pub const MAX_FILE_BYTES: usize = 200 * 1024;
/// Largest skill, all files together.
pub const MAX_SKILL_BYTES: usize = 1024 * 1024;
/// Most files in one skill.
pub const MAX_FILES: usize = 200;

/// One file of a skill, path relative to the skill folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillFile {
    pub path: String,
    pub content: String,
}

/// What a skill needs to touch, which decides where it can work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runs {
    /// Only text, or tools through Amoeba: any AI client.
    Chat,
    /// Files or commands on the user's computer: clients with a terminal.
    Workspace,
    /// A script that takes input and returns output, run by Amoeba.
    /// Not supported yet (AMOEBA-20).
    Sandbox,
}

impl Runs {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "chat" => Some(Self::Chat),
            "workspace" => Some(Self::Workspace),
            "sandbox" => Some(Self::Sandbox),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Workspace => "workspace",
            Self::Sandbox => "sandbox",
        }
    }
}

/// One `requires` entry: an operation on a service, as the gateway names
/// them. Advisory only; it never grants anything.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Requirement {
    pub service: String,
    pub operation: String,
}

/// The parsed frontmatter of a `SKILL.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillMeta {
    pub name: String,
    pub description: String,
    /// Search phrases, in any language.
    pub triggers: Vec<String>,
    pub requires: Vec<Requirement>,
    /// The author's suggested type; an admin confirms the real one.
    pub runs: Option<Runs>,
}

#[derive(Deserialize)]
struct RawFrontmatter {
    name: Option<serde_yaml::Value>,
    description: Option<serde_yaml::Value>,
    #[serde(default)]
    metadata: Option<BTreeMap<String, serde_yaml::Value>>,
}

/// `name`: lowercase letters, digits and single hyphens, 1 to 64 characters.
pub fn is_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A relative path with no `..`, no absolute or hidden parts, and no
/// backslashes or empty parts.
pub fn is_safe_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 255 || path.starts_with('/') || path.contains('\\') {
        return false;
    }
    path.split('/').all(|part| {
        !part.is_empty()
            && !part.starts_with('.')
            && part != ".."
            && !part.chars().any(|c| c.is_control() || c == ':')
    })
}

/// The `SKILL.md` frontmatter as JSON, verbatim: every field the author
/// wrote, as the MCP Skills extension (SEP-2640) requires of a listing.
pub fn frontmatter_json(text: &str) -> Option<serde_json::Value> {
    let value: serde_yaml::Value = serde_yaml::from_str(frontmatter(text)?).ok()?;
    let json = serde_json::to_value(value).ok()?;
    json.is_object().then_some(json)
}

/// `sha256:<64 hex>` of a file's raw bytes, the digest format of SEP-2640.
pub fn file_digest(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

/// Splits the YAML frontmatter from a `SKILL.md`.
fn frontmatter(text: &str) -> Option<&str> {
    let rest = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))?;
    let end = rest.find("\n---")?;
    Some(&rest[..end])
}

fn yaml_text(value: &serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::String(s) => Some(s.clone()),
        serde_yaml::Value::Number(n) => Some(n.to_string()),
        serde_yaml::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Comma-separated text or a YAML list, as a list of trimmed items.
fn list(value: &serde_yaml::Value) -> Result<Vec<String>, String> {
    let items = match value {
        serde_yaml::Value::Sequence(seq) => seq
            .iter()
            .map(|v| yaml_text(v).ok_or_else(|| "list items must be text".to_string()))
            .collect::<Result<Vec<_>, _>>()?,
        other => yaml_text(other)
            .ok_or_else(|| "must be text or a list".to_string())?
            .split(',')
            .map(str::to_string)
            .collect(),
    };
    Ok(items
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect())
}

/// Parses one `requires` entry, split at the first colon because MCP tool
/// operations contain one (`github-mcp:tool:list_issues`).
pub fn parse_requirement(entry: &str) -> Result<Requirement, String> {
    let Some((service, operation)) = entry.split_once(':') else {
        return Err(format!(
            "requires entry `{entry}` must be service:operation"
        ));
    };
    let (service, operation) = (service.trim(), operation.trim());
    let service_ok = !service.is_empty()
        && service
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if !service_ok {
        return Err(format!(
            "requires entry `{entry}` has an invalid service name"
        ));
    }
    if operation.is_empty() || operation.chars().any(char::is_whitespace) {
        return Err(format!("requires entry `{entry}` has an invalid operation"));
    }
    if entry.contains('*') {
        return Err(format!(
            "requires entry `{entry}` uses a wildcard; name each operation"
        ));
    }
    Ok(Requirement {
        service: service.to_string(),
        operation: operation.to_string(),
    })
}

/// Parses a `SKILL.md`'s frontmatter, without checking it against a folder.
pub fn parse_skill_md(text: &str) -> Result<SkillMeta, Vec<String>> {
    let Some(yaml) = frontmatter(text) else {
        return Err(vec![
            "SKILL.md must start with YAML frontmatter between --- lines".into(),
        ]);
    };
    let raw: RawFrontmatter = serde_yaml::from_str(yaml)
        .map_err(|e| vec![format!("SKILL.md frontmatter is not valid YAML: {e}")])?;
    let mut errors = Vec::new();
    let name = raw.name.as_ref().and_then(yaml_text).unwrap_or_default();
    let description = raw
        .description
        .as_ref()
        .and_then(yaml_text)
        .unwrap_or_default()
        .trim()
        .to_string();
    if name.is_empty() {
        errors.push("SKILL.md needs a `name`".into());
    } else if !is_skill_name(&name) {
        errors.push(format!(
            "name `{name}` must use lowercase letters, digits and hyphens"
        ));
    }
    if description.is_empty() {
        errors.push("SKILL.md needs a `description`".into());
    } else if description.len() > 1024 {
        errors.push("description is longer than 1024 characters".into());
    }
    let metadata = raw.metadata.unwrap_or_default();
    let triggers = match metadata.get("triggers").map(list) {
        Some(Ok(t)) => t,
        Some(Err(e)) => {
            errors.push(format!("metadata.triggers {e}"));
            Vec::new()
        }
        None => Vec::new(),
    };
    let mut requires = Vec::new();
    match metadata.get("requires").map(list) {
        Some(Ok(entries)) => {
            for entry in entries {
                match parse_requirement(&entry) {
                    Ok(r) => requires.push(r),
                    Err(e) => errors.push(e),
                }
            }
        }
        Some(Err(e)) => errors.push(format!("metadata.requires {e}")),
        None => {}
    }
    requires.sort();
    requires.dedup();
    let runs = match metadata.get("runs").map(yaml_text) {
        Some(Some(v)) => match Runs::parse(&v) {
            Some(r) => Some(r),
            None => {
                errors.push(format!(
                    "metadata.runs `{v}` must be chat, workspace or sandbox"
                ));
                None
            }
        },
        Some(None) => {
            errors.push("metadata.runs must be text".into());
            None
        }
        None => None,
    };
    if errors.is_empty() {
        Ok(SkillMeta {
            name,
            description,
            triggers,
            requires,
            runs,
        })
    } else {
        Err(errors)
    }
}

/// Checks a whole skill folder as proposed under `name`. Returns the parsed
/// `SKILL.md` or every problem found.
pub fn validate_skill(name: &str, files: &[SkillFile]) -> Result<SkillMeta, Vec<String>> {
    let mut errors = Vec::new();
    if !is_skill_name(name) {
        errors.push(format!(
            "name `{name}` must use lowercase letters, digits and hyphens"
        ));
    }
    if files.is_empty() {
        errors.push("a skill needs at least SKILL.md".into());
    }
    if files.len() > MAX_FILES {
        errors.push(format!("a skill can have at most {MAX_FILES} files"));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut total = 0;
    for file in files {
        if !is_safe_path(&file.path) {
            errors.push(format!(
                "path `{}` must be relative, with no `..`, hidden or absolute parts",
                file.path
            ));
        }
        if !seen.insert(file.path.as_str()) {
            errors.push(format!("path `{}` appears twice", file.path));
        }
        if file.content.contains('\0') {
            errors.push(format!("`{}` is not a text file", file.path));
        }
        if file.content.len() > MAX_FILE_BYTES {
            errors.push(format!(
                "`{}` is larger than {} KiB",
                file.path,
                MAX_FILE_BYTES / 1024
            ));
        }
        total += file.content.len();
    }
    // A file and a folder with the same name cannot both exist in Git.
    for path in &seen {
        let prefix = format!("{path}/");
        if seen.iter().any(|other| other.starts_with(&prefix)) {
            errors.push(format!("`{path}` is both a file and a folder"));
        }
    }
    if total > MAX_SKILL_BYTES {
        errors.push(format!(
            "the skill is larger than {} KiB",
            MAX_SKILL_BYTES / 1024
        ));
    }
    let meta = match files.iter().find(|f| f.path == "SKILL.md") {
        None => {
            errors.push("a skill needs a SKILL.md at its top".into());
            None
        }
        Some(skill_md) => match parse_skill_md(&skill_md.content) {
            Ok(meta) => {
                if meta.name != name {
                    errors.push(format!(
                        "SKILL.md name `{}` must match its folder `{name}`",
                        meta.name
                    ));
                }
                Some(meta)
            }
            Err(mut e) => {
                errors.append(&mut e);
                None
            }
        },
    };
    match meta {
        Some(meta) if errors.is_empty() => Ok(meta),
        _ => Err(errors),
    }
}

const SCRIPT_EXTENSIONS: &[&str] = &[
    "py", "sh", "bash", "js", "mjs", "cjs", "ts", "rb", "pl", "ps1", "bat",
];

/// Words that mean a skill works on the user's own files or tools.
const LOCAL_WORDS: &[&str] = &[
    "codebase",
    "repository",
    "repo",
    "git ",
    "npm ",
    "pnpm ",
    "yarn ",
    "cargo ",
    "pip ",
    "terminal",
    "command line",
    "run the command",
    "working directory",
    "local file",
    "your files",
];

/// Files that look like scripts.
pub fn script_files(files: &[SkillFile]) -> Vec<String> {
    files
        .iter()
        .filter(|f| {
            f.path.starts_with("scripts/")
                || f.path
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| SCRIPT_EXTENSIONS.contains(&ext))
                || f.content.starts_with("#!")
        })
        .map(|f| f.path.clone())
        .collect()
}

/// Amoeba's suggested type for a skill; an admin confirms it. Scripts and
/// words about local files or commands suggest `workspace`; when unsure,
/// `workspace` too. Only plain instructions suggest `chat`. `sandbox` is
/// never suggested until it can run (AMOEBA-20).
pub fn suggest_type(files: &[SkillFile]) -> Runs {
    if !script_files(files).is_empty() {
        return Runs::Workspace;
    }
    let local = files.iter().any(|f| {
        let text = f.content.to_lowercase();
        LOCAL_WORDS.iter().any(|w| text.contains(w)) || text.contains("```bash")
    });
    if local { Runs::Workspace } else { Runs::Chat }
}

/// A hash over every file in the skill (path and content), so any edit
/// changes it. Hex, first 12 characters.
pub fn content_hash(files: &[SkillFile]) -> String {
    let mut sorted: Vec<&SkillFile> = files.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    let mut hasher = Sha256::new();
    for f in sorted {
        hasher.update((f.path.len() as u64).to_be_bytes());
        hasher.update(f.path.as_bytes());
        hasher.update((f.content.len() as u64).to_be_bytes());
        hasher.update(f.content.as_bytes());
    }
    let digest = hasher.finalize();
    digest.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(path: &str, content: &str) -> SkillFile {
        SkillFile {
            path: path.into(),
            content: content.into(),
        }
    }

    const MD: &str = "---\nname: month-end-close\ndescription: Close the monthly books in Odoo\nmetadata:\n  triggers: \"close the books, tutup buku\"\n  requires: \"odoo:account.move.read, github-mcp:tool:list_issues\"\n  runs: \"chat\"\n---\n# Steps\n";

    #[test]
    fn parses_amoeba_metadata() {
        let meta = validate_skill("month-end-close", &[f("SKILL.md", MD)]).unwrap();
        assert_eq!(meta.triggers, vec!["close the books", "tutup buku"]);
        assert_eq!(meta.runs, Some(Runs::Chat));
        assert_eq!(
            meta.requires,
            vec![
                Requirement {
                    service: "github-mcp".into(),
                    operation: "tool:list_issues".into()
                },
                Requirement {
                    service: "odoo".into(),
                    operation: "account.move.read".into()
                },
            ]
        );
    }

    #[test]
    fn requires_and_runs_are_optional() {
        let md = "---\nname: tone\ndescription: Our writing tone\n---\nBe brief.";
        let meta = validate_skill("tone", &[f("SKILL.md", md)]).unwrap();
        assert!(meta.requires.is_empty());
        assert_eq!(meta.runs, None);
    }

    #[test]
    fn rejects_bad_names_and_mismatched_folders() {
        assert!(!is_skill_name("Month"));
        assert!(!is_skill_name("a--b"));
        assert!(!is_skill_name("-a"));
        assert!(is_skill_name("a1-b2"));
        let errs = validate_skill("other", &[f("SKILL.md", MD)]).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("must match its folder")));
    }

    #[test]
    fn rejects_missing_fields() {
        let errs = validate_skill("x", &[f("SKILL.md", "---\nname: x\n---\n")]).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("description")));
        let errs = validate_skill("x", &[f("SKILL.md", "no frontmatter")]).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("frontmatter")));
        let errs = validate_skill("x", &[f("README.md", "hi")]).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("SKILL.md")));
    }

    #[test]
    fn rejects_wildcards_and_bad_requires() {
        assert!(parse_requirement("odoo:*").is_err());
        assert!(parse_requirement("odoo").is_err());
        assert!(parse_requirement(":read").is_err());
        assert!(parse_requirement("Odoo:read").is_err());
        assert_eq!(
            parse_requirement("github-mcp:tool:list_issues")
                .unwrap()
                .operation,
            "tool:list_issues"
        );
    }

    #[test]
    fn rejects_unknown_runs() {
        let md = "---\nname: x\ndescription: d\nmetadata:\n  runs: server\n---\n";
        let errs = validate_skill("x", &[f("SKILL.md", md)]).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("metadata.runs")));
    }

    #[test]
    fn rejects_unsafe_paths_binary_and_large_files() {
        let md = "---\nname: x\ndescription: d\n---\n";
        for bad in [
            "../a",
            "/etc/passwd",
            ".env",
            "a/.git/config",
            "a//b",
            "a\\b",
        ] {
            let errs = validate_skill("x", &[f("SKILL.md", md), f(bad, "t")]).unwrap_err();
            assert!(errs.iter().any(|e| e.contains("must be relative")), "{bad}");
        }
        let errs = validate_skill("x", &[f("SKILL.md", md), f("a.bin", "a\0b")]).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("not a text file")));
        let big = "a".repeat(MAX_FILE_BYTES + 1);
        let errs = validate_skill("x", &[f("SKILL.md", md), f("big.md", &big)]).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("larger than 200 KiB")));
        let chunk = "a".repeat(MAX_FILE_BYTES);
        let many: Vec<_> = std::iter::once(f("SKILL.md", md))
            .chain((0..6).map(|i| f(&format!("r{i}.md"), &chunk)))
            .collect();
        let errs = validate_skill("x", &many).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("skill is larger")));
    }

    #[test]
    fn suggests_types() {
        let md = "---\nname: x\ndescription: d\n---\nWrite politely.";
        assert_eq!(suggest_type(&[f("SKILL.md", md)]), Runs::Chat);
        assert_eq!(
            suggest_type(&[f("SKILL.md", md), f("scripts/run.py", "print(1)")]),
            Runs::Workspace
        );
        // No scripts, but it needs a local Git project.
        let review = "---\nname: x\ndescription: d\n---\nRead the diff in the codebase.";
        assert_eq!(suggest_type(&[f("SKILL.md", review)]), Runs::Workspace);
    }

    #[test]
    fn hash_covers_every_file() {
        let a = [f("SKILL.md", MD), f("references/x.md", "one")];
        let b = [f("SKILL.md", MD), f("references/x.md", "two")];
        let c = [f("references/x.md", "one"), f("SKILL.md", MD)];
        assert_ne!(content_hash(&a), content_hash(&b));
        assert_eq!(content_hash(&a), content_hash(&c));
        assert_eq!(content_hash(&a).len(), 12);
    }
}
