//! `docs/settings.md` lists every `AMOEBA_*` variable Amoeba reads, and only
//! those: a new setting cannot ship without a line there, and a removed one
//! cannot stay documented.

use regex_lite::Regex;
use std::collections::BTreeSet;
use std::path::Path;

/// Names that look like settings but are not: the backup archive's first
/// entry, and variables only the tests set.
fn not_a_setting(name: &str) -> bool {
    name == "AMOEBA_BACKUP" || name.contains("_TEST_")
}

fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Every variable the gateway, amoeba-admin and amoeba-mcp read (a string
/// literal in `src/`), the Compose files pass on (`${AMOEBA_…}`) and the
/// install scripts take (`${AMOEBA_…:-default}`).
fn read_by_amoeba() -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let literal = Regex::new(r#""(AMOEBA_[A-Z0-9_]+)""#).unwrap();
    let mut files = Vec::new();
    rust_files(Path::new("src"), &mut files);
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        names.extend(literal.captures_iter(&text).map(|c| c[1].to_string()));
    }
    let compose = Regex::new(r"\$\{(AMOEBA_[A-Z0-9_]+)").unwrap();
    for entry in std::fs::read_dir(".").unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        // The nightly test's own file is not for users.
        if name.starts_with("docker-compose")
            && name.ends_with(".yml")
            && name != "docker-compose.e2e.yml"
        {
            let text = std::fs::read_to_string(&path).unwrap();
            names.extend(compose.captures_iter(&text).map(|c| c[1].to_string()));
        }
    }
    let script = Regex::new(r"\$\{(AMOEBA_[A-Z0-9_]+):-").unwrap();
    for file in ["scripts/install.sh", "scripts/install-binaries.sh"] {
        let text = std::fs::read_to_string(file).unwrap();
        names.extend(script.captures_iter(&text).map(|c| c[1].to_string()));
    }
    names.retain(|n| !not_a_setting(n));
    names
}

/// The names in the first column of the page's tables.
fn documented() -> BTreeSet<String> {
    let row = Regex::new(r"(?m)^\| `(AMOEBA_[A-Z0-9_]+)` \|").unwrap();
    let text = std::fs::read_to_string("docs/settings.md").unwrap();
    row.captures_iter(&text).map(|c| c[1].to_string()).collect()
}

#[test]
fn every_setting_is_on_the_settings_page() {
    let read = read_by_amoeba();
    let listed = documented();
    let missing: Vec<_> = read.difference(&listed).collect();
    let stale: Vec<_> = listed.difference(&read).collect();
    assert!(
        missing.is_empty(),
        "read by Amoeba but not in docs/settings.md: {missing:?}"
    );
    assert!(
        stale.is_empty(),
        "in docs/settings.md but read by nothing: {stale:?}"
    );
}

#[test]
fn the_check_finds_settings() {
    // A regex that matched nothing would pass the test above trivially.
    let read = read_by_amoeba();
    for name in [
        "AMOEBA_DECOY_LOCKDOWN",
        "AMOEBA_VERSION",
        "AMOEBA_DIR",
        "AMOEBA_URL",
    ] {
        assert!(read.contains(name), "{name} was not found in the code");
    }
    assert!(documented().len() > 50);
}
