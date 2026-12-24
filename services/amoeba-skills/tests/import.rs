//! Importing skills from other Git repos (AMOEBA-19), against local
//! upstream repos made with the `git` command. `file://` is allowed only
//! because the test config says so; the service allows HTTPS only.

use amoeba_skills::import::{Choice, ImportConfig, ImportRequest, check_url, resolve_link};
use amoeba_skills::store::{GitStore, SkillStore, StoreError};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write(dir: &Path, path: &str, content: &str) {
    let p = dir.join(path);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn md(name: &str, extra: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: The {name} skill\n{extra}---\n{body}\n")
}

/// An upstream shaped like `mattpocock/skills`: nested folders, a plugin
/// list that leaves out drafts, a licence, and links between skills.
fn upstream(root: &Path, name: &str) -> std::path::PathBuf {
    let dir = root.join("upstreams").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q", "-b", "main"]);
    write(&dir, "LICENSE", "MIT");
    write(
        &dir,
        ".claude-plugin/plugin.json",
        r#"{"skills":["./skills/engineering/tdd","./skills/engineering/to-spec"]}"#,
    );
    write(
        &dir,
        "skills/engineering/tdd/SKILL.md",
        &md(
            "tdd",
            "disable-model-invocation: true\n",
            "Write the test first. See ../to-spec/SKILL.md.",
        ),
    );
    write(
        &dir,
        "skills/engineering/tdd/references/cycle.md",
        "red green refactor",
    );
    write(
        &dir,
        "skills/engineering/to-spec/SKILL.md",
        &md("to-spec", "", "Turn notes into a spec."),
    );
    write(
        &dir,
        "skills/drafts/wip/SKILL.md",
        "---\nname: wip\n---\nno description",
    );
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "init"]);
    dir
}

fn cfg() -> ImportConfig {
    ImportConfig {
        allow_local: true,
        ..Default::default()
    }
}

fn choice(runs: &str) -> Choice {
    serde_json::from_value(serde_json::json!({ "runs": runs })).unwrap()
}

fn request(up: &Path, commit: &str, choices: &BTreeMap<String, Choice>) -> ImportRequest {
    ImportRequest {
        url: url(up),
        commit: commit.to_string(),
        git_ref: None,
        token_secret: None,
        skills: choices.clone(),
    }
}

fn url(dir: &Path) -> String {
    format!("file://{}", dir.display())
}

#[test]
fn preview_import_link_sync_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, _) = GitStore::open(tmp.path().join("skills.git"), None).unwrap();
    let up = upstream(tmp.path(), "skills");
    let cfg = cfg();

    let preview = store.import_preview(&cfg, &url(&up), None, None).unwrap();
    assert_eq!(preview.id, "upstreams-skills");
    let by: BTreeMap<_, _> = preview
        .skills
        .iter()
        .map(|c| (c.name.as_str(), c))
        .collect();
    assert!(by["tdd"].preselected && by["to-spec"].preselected);
    assert!(!by["wip"].preselected && !by["wip"].errors.is_empty());
    assert!(by["tdd"].user_invoked_only);
    assert!(
        store.list().unwrap().is_empty(),
        "a preview publishes nothing"
    );

    let mut choices = BTreeMap::new();
    choices.insert("tdd".to_string(), choice("workspace"));
    choices.insert("to-spec".to_string(), choice("chat"));
    let published = store
        .import(&cfg, "root", request(&up, &preview.commit, &choices))
        .unwrap();
    assert_eq!(published.len(), 2);
    let tdd = published.iter().find(|p| p.name == "tdd").unwrap();
    assert_eq!(tdd.id, "upstreams-skills_tdd");
    assert_eq!(tdd.route, "imported/upstreams-skills/tdd");
    assert_eq!(
        tdd.note.as_deref(),
        Some("Use only when the user asks for it.")
    );

    // The copy is exact, licence included.
    let tree = git2::Repository::open_bare(tmp.path().join("skills.git")).unwrap();
    let main = tree
        .find_reference("refs/heads/main")
        .unwrap()
        .peel_to_tree()
        .unwrap();
    assert!(
        main.get_path(Path::new("imported/upstreams/skills/LICENSE"))
            .is_ok()
    );

    // A link to another skill sends the reader to that skill's tool, so
    // the gateway checks access to it; its own files read normally.
    let err = store
        .read_imported("upstreams-skills", "tdd", None, Some("../to-spec/SKILL.md"))
        .unwrap_err();
    assert!(
        matches!(&err, StoreError::Refused(m) if m.contains("amoeba-skills__upstreams-skills_to-spec_read")),
        "{err:?}"
    );
    let (v1, file) = store
        .read_imported("upstreams-skills", "tdd", None, Some("references/cycle.md"))
        .unwrap();
    assert_eq!(file.unwrap().content, "red green refactor");
    assert!(
        store
            .read_imported(
                "upstreams-skills",
                "tdd",
                None,
                Some("../../../../../etc/passwd")
            )
            .is_err()
    );
    assert!(
        store
            .read_imported("upstreams-skills", "wip", None, None)
            .is_err(),
        "not chosen"
    );

    // Upstream changes: users keep the old version until it is published.
    write(
        &up,
        "skills/engineering/tdd/SKILL.md",
        &md(
            "tdd",
            "metadata:\n  requires: \"github-mcp:tool:list_issues\"\n",
            "v2",
        ),
    );
    write(
        &up,
        "skills/engineering/tdd/scripts/check.sh",
        "#!/bin/sh\necho hi",
    );
    git(&up, &["add", "-A"]);
    git(&up, &["commit", "-q", "-m", "v2"]);
    let pending = store.sync(&cfg, "upstreams-skills").unwrap();
    assert!(!pending.history_rewritten);
    let p = pending.skills.iter().find(|s| s.name == "tdd").unwrap();
    assert!(p.needs_review.iter().any(|n| n == "requires changed"));
    assert!(p.needs_review.iter().any(|n| n.contains("scripts")));
    let (still, _) = store
        .read_imported("upstreams-skills", "tdd", None, None)
        .unwrap();
    assert_eq!(still.version, v1.version);

    let mut update = BTreeMap::new();
    update.insert("tdd".to_string(), choice("workspace"));
    store
        .publish_update("root", "upstreams-skills", &update)
        .unwrap();
    let (v2, _) = store
        .read_imported("upstreams-skills", "tdd", None, None)
        .unwrap();
    assert_ne!(v2.version, v1.version);
    assert!(v2.files.iter().any(|f| f.content.contains("v2")));

    // A rolled-back version does not come back on the next sync.
    store
        .rollback_imported("root", "upstreams-skills", "tdd", &v1.version)
        .unwrap();
    write(&up, "skills/engineering/tdd/SKILL.md", &md("tdd", "", "v3"));
    git(&up, &["add", "-A"]);
    git(&up, &["commit", "-q", "-m", "v3"]);
    store.sync(&cfg, "upstreams-skills").unwrap();
    let err = store
        .publish_update("root", "upstreams-skills", &update)
        .unwrap_err();
    assert!(matches!(err, StoreError::Refused(m) if m.contains("rolled back")));
    let (now, _) = store
        .read_imported("upstreams-skills", "tdd", None, None)
        .unwrap();
    assert!(
        now.files
            .iter()
            .any(|f| f.content.contains("Write the test first"))
    );

    // The Git host is gone: sync fails, skills still load.
    std::fs::remove_dir_all(&up).unwrap();
    assert!(store.sync(&cfg, "upstreams-skills").is_err());
    assert!(
        store
            .read_imported("upstreams-skills", "to-spec", None, None)
            .is_ok()
    );
}

#[test]
fn two_sources_with_the_same_skill_name_both_work() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, _) = GitStore::open(tmp.path().join("skills.git"), None).unwrap();
    let cfg = cfg();
    for name in ["skills", "other"] {
        let up = upstream(tmp.path(), name);
        let preview = store.import_preview(&cfg, &url(&up), None, None).unwrap();
        let mut choices = BTreeMap::new();
        choices.insert("tdd".to_string(), choice("workspace"));
        store
            .import(&cfg, "root", request(&up, &preview.commit, &choices))
            .unwrap();
    }
    let ids: Vec<String> = store.list().unwrap().into_iter().map(|p| p.id).collect();
    assert_eq!(ids, vec!["upstreams-other_tdd", "upstreams-skills_tdd"]);
    assert!(
        store
            .read_imported("upstreams-other", "tdd", None, None)
            .is_ok()
    );
    assert!(
        store
            .read_imported("upstreams-skills", "tdd", None, None)
            .is_ok()
    );
}

#[test]
fn tokens_stay_out_of_the_stored_config_and_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("skills.git");
    let (store, _) = GitStore::open(&path, None).unwrap();
    let up = upstream(tmp.path(), "skills");
    // SAFETY: tests in this file do not read this variable concurrently.
    unsafe { std::env::set_var("SKILLS_TEST_TOKEN", "ghp_secret123") };
    store
        .import_preview(&cfg(), &url(&up), None, Some("SKILLS_TEST_TOKEN"))
        .unwrap();
    let config = std::fs::read_to_string(path.join("config")).unwrap();
    assert!(!config.contains("ghp_secret123") && !config.contains("extraHeader"));
    let err = store
        .import_preview(
            &cfg(),
            &format!("file://{}/missing", tmp.path().display()),
            None,
            Some("SKILLS_TEST_TOKEN"),
        )
        .unwrap_err();
    assert!(!format!("{err:?}").contains("ghp_secret123"));
    // Only a secret's name is accepted, never a token.
    assert!(
        store
            .import_preview(&cfg(), &url(&up), None, Some("ghp_secret123"))
            .is_err()
    );
}

#[test]
fn urls_must_be_https_and_not_internal() {
    let cfg = ImportConfig::default();
    for bad in [
        "http://github.com/a/b",
        "file:///tmp/x",
        "https://user:token@github.com/a/b",
        "https://127.0.0.1/a/b",
        "https://10.1.2.3/a/b",
        "https://169.254.169.254/a/b",
        "https://[::1]/a/b",
        "https://localhost/a/b",
        "https://github.com/",
    ] {
        assert!(check_url(bad, &cfg).is_err(), "{bad}");
    }
    let allowed = ImportConfig {
        allowed_hosts: vec!["git.corp".into()],
        ..Default::default()
    };
    assert_eq!(
        check_url("https://git.corp/team/Skills.git", &allowed).unwrap(),
        ("team".to_string(), "skills".to_string())
    );
}

#[test]
fn links_resolve_inside_the_repo_only() {
    assert_eq!(
        resolve_link("skills/a", "../b/SKILL.md").as_deref(),
        Some("skills/b/SKILL.md")
    );
    assert_eq!(
        resolve_link("skills/a", "refs/x.md").as_deref(),
        Some("skills/a/refs/x.md")
    );
    assert_eq!(resolve_link("skills/a", "../../../x"), None);
    assert_eq!(resolve_link("skills/a", "/etc/passwd"), None);
    assert_eq!(resolve_link("skills/a", "../.git/config"), None);
}
