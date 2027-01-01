//! Skills imported from other Git repositories, such as `mattpocock/skills`
//! (AMOEBA-19). An admin previews a repo, picks skills and confirms each
//! type; Amoeba copies the repo exactly into `imported/<owner>/<repo>/` at
//! a pinned commit and keeps its own settings apart in
//! `amoeba/<owner>/<repo>.yaml`, so a sync never overwrites them.
//!
//! "Sync now" fetches the source into `refs/amoeba/upstream/<source>`;
//! nothing goes live until an admin publishes it. A third-party update is
//! never published automatically. Fetching uses the `git` command over
//! HTTPS only, pinned to the address that was checked, with no hooks,
//! submodules, LFS or redirects; no script in the repo ever runs.

use crate::store::{GitStore, Published, Result, SkillVersion, StoreError, one_line, signature};
use crate::validate::{
    Runs, SkillFile, content_hash, is_safe_path, parse_requirement, parse_skill_md, script_files,
    suggest_type,
};
use git2::build::TreeUpdateBuilder;
use git2::{FileMode, ObjectType, Oid, Repository, Tree, TreeWalkMode, TreeWalkResult};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Tool names longer than this are dropped by the gateway's catalog tools.
pub const MAX_TOOL_NAME: usize = 96;
const MAX_REPO_FILES: usize = 5000;
const MAX_REPO_BYTES: u64 = 50 * 1024 * 1024;

/// How fetching is allowed to work.
#[derive(Debug, Clone)]
pub struct ImportConfig {
    /// Hosts that may resolve to internal addresses: a self-hosted Git
    /// server an admin added (`SKILLS_GIT_ALLOWED_HOSTS`). Still pinned.
    pub allowed_hosts: Vec<String>,
    pub timeout: Duration,
    /// Looks up a host's addresses. Tests replace it to play a DNS server
    /// that changes its answer.
    pub resolve: fn(&str, u16) -> std::io::Result<Vec<IpAddr>>,
    /// Tests only: allow `file://` sources.
    pub allow_local: bool,
}

impl Default for ImportConfig {
    fn default() -> Self {
        Self {
            allowed_hosts: Vec::new(),
            timeout: Duration::from_secs(120),
            resolve: |host, port| Ok((host, port).to_socket_addrs()?.map(|a| a.ip()).collect()),
            allow_local: false,
        }
    }
}

/// Amoeba's settings for one imported repo. Values here win over the same
/// field in `SKILL.md`. Roles stay in the access catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSettings {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#ref: Option<String>,
    /// Name of the app secret (an environment variable) holding a read
    /// token for a private repo. Never the token itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_secret: Option<String>,
    /// The upstream commit the live copy was taken from.
    pub commit: String,
    #[serde(default)]
    pub skills: BTreeMap<String, ImportedSkill>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedSkill {
    /// The skill's folder inside the repo.
    pub path: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs: Option<Runs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triggers: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires: Option<String>,
    /// Rolled back: kept out of updates until an admin releases it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
}

/// One skill found in a repo, for the admin to choose.
#[derive(Debug, Clone, Serialize)]
pub struct Candidate {
    pub name: String,
    pub path: String,
    pub description: String,
    pub suggested_type: Runs,
    pub scripts: Vec<String>,
    /// What to read closely before publishing; any warning means the
    /// choice needs `acknowledge_warnings`.
    pub warnings: Vec<crate::validate::Warning>,
    pub errors: Vec<String>,
    /// Listed in `.claude-plugin/plugin.json`.
    pub preselected: bool,
    /// `disable-model-invocation: true`: only when the user asks.
    pub user_invoked_only: bool,
    pub tool_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Preview {
    pub source: String,
    pub id: String,
    pub commit: String,
    pub skills: Vec<Candidate>,
}

/// What changed upstream for one skill since the live copy.
#[derive(Debug, Clone, Serialize)]
pub struct PendingSkill {
    pub name: String,
    pub path: String,
    /// `new`, `changed` or `deleted`.
    pub change: &'static str,
    pub enabled: bool,
    pub held: bool,
    /// Why an admin must look: requires, scripts, type, new, invalid.
    pub needs_review: Vec<String>,
    /// The new version's warnings.
    pub warnings: Vec<crate::validate::Warning>,
    pub files: Vec<crate::store::FileChange>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Pending {
    pub id: String,
    pub live_commit: String,
    pub upstream_commit: Option<String>,
    /// The new commit does not descend from the live one.
    pub history_rewritten: bool,
    pub skills: Vec<PendingSkill>,
}

/// What an admin chose after a preview.
#[derive(Debug, Clone, Deserialize)]
pub struct ImportRequest {
    pub url: String,
    /// The commit the preview showed; a newer one is a conflict.
    pub commit: String,
    #[serde(default, rename = "ref")]
    pub git_ref: Option<String>,
    #[serde(default)]
    pub token_secret: Option<String>,
    /// The skills to publish, by name, each with its confirmed type.
    pub skills: BTreeMap<String, Choice>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Choice {
    pub runs: Option<String>,
    #[serde(default)]
    pub triggers: Option<String>,
    #[serde(default)]
    pub requires: Option<String>,
    /// Publish a held (rolled-back) skill's update anyway.
    #[serde(default)]
    pub release: bool,
    /// The admin read this skill's warnings; needed when there are any.
    #[serde(default)]
    pub acknowledge_warnings: bool,
}

/// Whether `ip` is off the public internet. The same ranges as the gateway's
/// `is_public_ip` (`src/net/url_guard.rs`); keep the two alike.
fn private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0
                // Carrier-grade NAT (also Tailscale).
                || (a == 100 && (64..128).contains(&b))
                // IETF protocol assignments, then benchmarking.
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b == 18 || b == 19))
                // Reserved, and broadcast.
                || a >= 240
        }
        IpAddr::V6(v6) => {
            let [first, second, ..] = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // Unique local, link-local, documentation.
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || (first == 0x2001 && second == 0x0db8)
                // NAT64 can reach private IPv4 ranges.
                || (first == 0x0064 && second == 0xff9b)
                // IPv4 written as IPv6, mapped or compatible.
                || v6.to_ipv4().is_some_and(|v4| private(IpAddr::V4(v4)))
        }
    }
}

/// The host and port of an `https://` URL's authority. Only plain names and
/// addresses pass, so Git cannot read the host differently from this check
/// and look up a name that was never pinned.
fn host_port(authority: &str) -> Option<(String, u16)> {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (ip, port) = rest.split_once(']')?;
        ip.parse::<Ipv6Addr>().ok()?;
        (
            ip,
            port.strip_prefix(':')
                .or(port.is_empty().then_some("443"))?,
        )
    } else {
        let (host, port) = authority.split_once(':').unwrap_or((authority, "443"));
        let plain = host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
        // `2130706433` and `0x7f.1` are addresses in disguise.
        let last = host.rsplit('.').next().unwrap_or_default();
        let numeric = last.bytes().all(|b| b.is_ascii_digit()) || last.starts_with("0x");
        if !plain || (numeric && host.parse::<Ipv4Addr>().is_err()) {
            return None;
        }
        (host, port)
    };
    if !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = port.parse().ok().filter(|p| *p != 0)?;
    Some((host.to_ascii_lowercase(), port))
}

/// The addresses `host` has now, refused when any is internal and no admin
/// allowed the host.
fn addresses(host: &str, port: u16, cfg: &ImportConfig) -> Result<Vec<IpAddr>> {
    let bad = |m: &str| StoreError::Invalid(vec![format!("repo URL {m}")]);
    let addrs = match host.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => (cfg.resolve)(host, port).map_err(|_| bad("host does not resolve"))?,
    };
    if addrs.is_empty() {
        return Err(bad("host does not resolve"));
    }
    if !host_is_allowed(host, cfg) && addrs.iter().copied().any(private) {
        return Err(bad("points to an internal address"));
    }
    Ok(addrs)
}

fn host_is_allowed(host: &str, cfg: &ImportConfig) -> bool {
    cfg.allowed_hosts
        .iter()
        .any(|h| h.eq_ignore_ascii_case(host))
}

/// Checks the host's addresses and returns the Git setting that makes Git
/// connect to those and never look the name up again. A DNS answer that
/// changes after the check cannot move the connection. `None` when the URL
/// holds an address, since there is no name to look up.
fn pin(url: &str, cfg: &ImportConfig) -> Result<Option<String>> {
    let (host, port) = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .and_then(host_port)
        .ok_or_else(|| StoreError::Invalid(vec!["repo URL has an invalid host".into()]))?;
    let addrs = addresses(&host, port, cfg)?;
    if host.parse::<IpAddr>().is_ok() {
        return Ok(None);
    }
    let list: Vec<String> = addrs
        .iter()
        .map(|ip| match ip {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        })
        .collect();
    Ok(Some(format!(
        "http.curloptResolve={host}:{port}:{}",
        list.join(",")
    )))
}

/// Checks a repo URL and returns `(owner, repo)`. HTTPS only, no user
/// info, and a host that does not resolve to an internal address unless
/// an admin allowed it.
pub fn check_url(url: &str, cfg: &ImportConfig) -> Result<(String, String)> {
    let bad = |m: &str| StoreError::Invalid(vec![format!("repo URL {m}")]);
    let rest = if let Some(rest) = url.strip_prefix("https://") {
        rest
    } else if cfg.allow_local && url.starts_with("file://") {
        let path = url.trim_start_matches("file://").trim_end_matches('/');
        let mut parts = path.rsplit('/');
        let repo = parts.next().unwrap_or_default().trim_end_matches(".git");
        let owner = parts.next().unwrap_or("local");
        return Ok((slug(owner), slug(repo)));
    } else {
        return Err(bad("must start with https://"));
    };
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(bad("has spaces"));
    }
    let (authority, path) = rest
        .split_once('/')
        .ok_or_else(|| bad("has no owner/repo"))?;
    if authority.contains('@') {
        return Err(bad("must not carry a user or token; name a secret instead"));
    }
    let (host, port) = host_port(authority).ok_or_else(|| bad("has an invalid host"))?;
    let segments: Vec<&str> = path
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let [.., owner, repo] = segments.as_slice() else {
        return Err(bad("has no owner/repo"));
    };
    if !host_is_allowed(&host, cfg) {
        if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".internal") {
            return Err(bad("points to an internal host"));
        }
        addresses(&host, port, cfg)?;
    }
    Ok((slug(owner), slug(repo.trim_end_matches(".git"))))
}

fn slug(s: &str) -> String {
    let s: String = s
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    s.trim_matches('-').to_string()
}

fn secret_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn upstream_ref(id: &str) -> String {
    format!("refs/amoeba/upstream/{id}")
}

fn settings_path(owner: &str, repo: &str) -> String {
    format!("amoeba/{owner}/{repo}.yaml")
}

fn copy_root(owner: &str, repo: &str) -> String {
    format!("{}/{owner}/{repo}", crate::store::IMPORTED_DIR)
}

/// `<owner>-<repo>`: one id per source, used in URLs and tool names.
pub fn source_id(owner: &str, repo: &str) -> String {
    format!("{owner}-{repo}")
}

fn tool_name(id: &str, name: &str) -> String {
    format!("{id}_{name}_read")
}

/// Runs `git fetch` into the store's repository, with a time limit and
/// nothing from the repo executed. Credentials, if any, go in through the
/// environment, never the URL, arguments or stored config.
fn fetch(
    store: &Path,
    url: &str,
    git_ref: &str,
    target: &str,
    token: Option<&str>,
    cfg: &ImportConfig,
) -> Result<()> {
    let pinned = if cfg.allow_local && url.starts_with("file://") {
        None
    } else {
        pin(url, cfg)?
    };
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir")
        .arg(store)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(["-c", "http.followRedirects=false"])
        .args(["-c", "protocol.allow=never"])
        .args(["-c", "protocol.https.allow=always"])
        .args(["-c", "submodule.recurse=false"])
        .args(["-c", "core.symlinks=false"]);
    if let Some(pinned) = pinned {
        cmd.arg("-c").arg(pinned);
    }
    if cfg.allow_local {
        cmd.args(["-c", "protocol.file.allow=always"]);
    }
    cmd.args([
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-recurse-submodules",
        "--no-write-fetch-head",
    ])
    .arg(url)
    .arg(format!("+{git_ref}:{target}"))
    .env_clear()
    .env("PATH", std::env::var_os("PATH").unwrap_or_default())
    .env("HOME", "/nonexistent")
    .env("GIT_TERMINAL_PROMPT", "0")
    .env("GIT_LFS_SKIP_SMUDGE", "1")
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .env("GIT_ASKPASS", "/bin/false")
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    if let Some(token) = token {
        use base64::Engine;
        let basic =
            base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"));
        cmd.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.extraHeader")
            .env(
                "GIT_CONFIG_VALUE_0",
                format!("Authorization: Basic {basic}"),
            );
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| StoreError::Internal(format!("running git: {e}")))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                let mut err = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    use std::io::Read;
                    let _ = stderr.read_to_string(&mut err);
                }
                // Never echo anything that might hold a credential.
                let err = match token {
                    Some(t) if !t.is_empty() => err.replace(t, "***"),
                    _ => err,
                };
                let first = err
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("fetch failed");
                return Err(StoreError::Refused(format!(
                    "could not fetch the repo: {}",
                    one_line(first)
                )));
            }
            Ok(None) if started.elapsed() > cfg.timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(StoreError::Refused(
                    "fetching the repo took too long".into(),
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(StoreError::Internal(e.to_string())),
        }
    }
}

/// Every blob in `tree` with its path, refusing links and oversized repos.
fn walk(repo: &Repository, tree: &Tree) -> Result<Vec<(String, Oid)>> {
    let mut out = Vec::new();
    let mut problem = None;
    let mut bytes = 0u64;
    tree.walk(TreeWalkMode::PreOrder, |dir, entry| {
        let path = format!("{dir}{}", entry.name().unwrap_or_default());
        match entry.kind() {
            Some(ObjectType::Blob) => {
                if entry.filemode() == i32::from(FileMode::Link) {
                    problem = Some(format!("{path} is a link; links are refused"));
                    return TreeWalkResult::Abort;
                }
                bytes += repo
                    .find_blob(entry.id())
                    .map(|b| b.size() as u64)
                    .unwrap_or(0);
                out.push((path, entry.id()));
                if out.len() > MAX_REPO_FILES || bytes > MAX_REPO_BYTES {
                    problem = Some("the repo is too large to import".into());
                    return TreeWalkResult::Abort;
                }
            }
            Some(ObjectType::Commit) => {
                // A submodule: never followed.
                return TreeWalkResult::Skip;
            }
            _ => {}
        }
        TreeWalkResult::Ok
    })
    .ok();
    match problem {
        Some(p) => Err(StoreError::Refused(p)),
        None => Ok(out),
    }
}

fn text(repo: &Repository, id: Oid) -> Option<String> {
    let blob = repo.find_blob(id).ok()?;
    let content = blob.content();
    if content.contains(&0) {
        return None;
    }
    String::from_utf8(content.to_vec()).ok()
}

/// The skill folders (those holding a `SKILL.md`) in a list of paths.
fn skill_dirs(paths: &[(String, Oid)]) -> Vec<String> {
    let mut dirs: Vec<String> = paths
        .iter()
        .filter_map(|(p, _)| {
            if p == "SKILL.md" {
                Some(String::new())
            } else {
                p.strip_suffix("/SKILL.md").map(str::to_string)
            }
        })
        .collect();
    dirs.sort();
    dirs
}

/// Files of the skill at `dir`, relative to it, leaving out nested skills.
fn skill_files(
    repo: &Repository,
    paths: &[(String, Oid)],
    dir: &str,
    all_dirs: &[String],
) -> Vec<SkillFile> {
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let nested: Vec<String> = all_dirs
        .iter()
        .filter(|d| *d != dir && d.starts_with(&prefix))
        .map(|d| format!("{d}/"))
        .collect();
    paths
        .iter()
        .filter(|(p, _)| p.starts_with(&prefix) && !nested.iter().any(|n| p.starts_with(n)))
        .filter_map(|(p, id)| {
            Some(SkillFile {
                path: p[prefix.len()..].to_string(),
                content: text(repo, *id)?,
            })
        })
        .collect()
}

fn frontmatter_flag(md: &str, key: &str) -> bool {
    let Some(rest) = md.strip_prefix("---\n") else {
        return false;
    };
    let Some(end) = rest.find("\n---") else {
        return false;
    };
    serde_yaml::from_str::<serde_yaml::Value>(&rest[..end])
        .ok()
        .and_then(|v| v.get(key).and_then(serde_yaml::Value::as_bool))
        .unwrap_or(false)
}

/// Paths or names listed in `.claude-plugin/plugin.json`.
fn plugin_skills(repo: &Repository, paths: &[(String, Oid)]) -> Option<BTreeSet<String>> {
    let (_, id) = paths
        .iter()
        .find(|(p, _)| p == ".claude-plugin/plugin.json")?;
    let json: serde_json::Value = serde_json::from_str(&text(repo, *id)?).ok()?;
    let list = json.get("skills")?.as_array()?;
    Some(
        list.iter()
            .filter_map(|v| v.as_str())
            .map(|s| s.trim_start_matches("./").trim_end_matches('/').to_string())
            .collect(),
    )
}

/// What the admin sees for a repo at a commit.
fn candidates(repo: &Repository, commit: Oid, id: &str) -> Result<Vec<Candidate>> {
    let tree = repo.find_commit(commit)?.tree()?;
    let paths = walk(repo, &tree)?;
    let dirs = skill_dirs(&paths);
    let listed = plugin_skills(repo, &paths);
    let mut out = Vec::new();
    for dir in &dirs {
        let files = skill_files(repo, &paths, dir, &dirs);
        let md = files
            .iter()
            .find(|f| f.path == "SKILL.md")
            .map(|f| f.content.clone())
            .unwrap_or_default();
        let mut errors = Vec::new();
        let (name, description) = match parse_skill_md(&md) {
            Ok(meta) => (meta.name, meta.description),
            Err(e) => {
                errors.extend(e);
                (
                    slug(dir.rsplit('/').next().unwrap_or("skill")),
                    String::new(),
                )
            }
        };
        let total: usize = files.iter().map(|f| f.content.len()).sum();
        if total > crate::validate::MAX_SKILL_BYTES {
            errors.push("the skill is larger than 1024 KiB".into());
        }
        let tool = tool_name(id, &name);
        if tool.len() > MAX_TOOL_NAME {
            errors.push(format!(
                "its tool name would be longer than {MAX_TOOL_NAME} characters"
            ));
        }
        let preselected = match &listed {
            Some(set) => set.contains(dir) || set.contains(&name),
            None => errors.is_empty(),
        };
        out.push(Candidate {
            user_invoked_only: frontmatter_flag(&md, "disable-model-invocation"),
            suggested_type: suggest_type(&files),
            scripts: script_files(&files),
            warnings: crate::validate::instruction_warnings(&files),
            path: dir.clone(),
            preselected: preselected && errors.is_empty(),
            tool_name: tool,
            errors,
            name,
            description,
        });
    }
    // Two folders with the same skill name in one repo: neither is usable.
    let mut seen = BTreeMap::<String, usize>::new();
    for c in &out {
        *seen.entry(c.name.clone()).or_default() += 1;
    }
    for c in &mut out {
        if seen[&c.name] > 1 {
            c.errors.push(format!(
                "another folder in this repo is also named {}",
                c.name
            ));
            c.preselected = false;
        }
    }
    Ok(out)
}

fn token_for(secret: Option<&str>) -> Result<Option<String>> {
    match secret {
        None => Ok(None),
        Some(name) if !secret_name_ok(name) => Err(StoreError::Invalid(vec![
            "token_secret must name an app secret, like GITHUB_TOKEN".into(),
        ])),
        Some(name) => std::env::var(name)
            .ok()
            .filter(|t| !t.trim().is_empty())
            .map(Some)
            .ok_or_else(|| StoreError::Refused(format!("the app secret {name} is not set"))),
    }
}

/// The text a reader gets for an imported skill's tool description.
pub const USER_INVOKED_NOTE: &str = "Use only when the user asks for it.";

impl GitStore {
    /// Fetches a repo and lists its skills. Nothing goes live.
    pub fn import_preview(
        &self,
        cfg: &ImportConfig,
        url: &str,
        git_ref: Option<&str>,
        token_secret: Option<&str>,
    ) -> Result<Preview> {
        let (owner, repo_name) = check_url(url, cfg)?;
        let id = source_id(&owner, &repo_name);
        let token = token_for(token_secret)?;
        let target = upstream_ref(&id);
        fetch(
            self.path(),
            url,
            git_ref.unwrap_or("HEAD"),
            &target,
            token.as_deref(),
            cfg,
        )?;
        let repo = self.repo()?;
        let commit = repo.find_reference(&target)?.peel_to_commit()?.id();
        Ok(Preview {
            source: url.to_string(),
            skills: candidates(&repo, commit, &id)?,
            commit: commit.to_string(),
            id,
        })
    }

    fn source_settings(
        repo: &Repository,
        tree: &Tree,
        owner: &str,
        name: &str,
    ) -> Result<Option<SourceSettings>> {
        let Some(id) = GitStore::entry_id(tree, &settings_path(owner, name)) else {
            return Ok(None);
        };
        serde_yaml::from_slice(repo.find_blob(id)?.content())
            .map(Some)
            .map_err(|e| StoreError::Internal(format!("source settings are invalid: {e}")))
    }

    /// Every imported source, for the console.
    pub fn import_sources(&self) -> Result<Vec<serde_json::Value>> {
        let repo = self.repo()?;
        let tree = GitStore::main(&repo)?.tree()?;
        Ok(Self::sources(&repo, &tree)?
            .into_iter()
            .map(|(o, r, s)| serde_json::json!({ "id": source_id(&o, &r), "settings": s }))
            .collect())
    }

    /// Every imported source: `(owner, repo, settings)`.
    fn sources(repo: &Repository, tree: &Tree) -> Result<Vec<(String, String, SourceSettings)>> {
        let mut out = Vec::new();
        let Ok(entry) = tree.get_path(Path::new("amoeba")) else {
            return Ok(out);
        };
        let amoeba = repo.find_tree(entry.id())?;
        for owner in amoeba.iter() {
            if owner.kind() != Some(ObjectType::Tree) {
                continue;
            }
            let owner_name = owner.name().unwrap_or_default().to_string();
            for file in repo.find_tree(owner.id())?.iter() {
                let Some(repo_name) = file.name().ok().and_then(|n| n.strip_suffix(".yaml")) else {
                    continue;
                };
                if let Some(s) = Self::source_settings(repo, tree, &owner_name, repo_name)? {
                    out.push((owner_name.clone(), repo_name.to_string(), s));
                }
            }
        }
        Ok(out)
    }

    fn find_source(
        repo: &Repository,
        tree: &Tree,
        id: &str,
    ) -> Result<(String, String, SourceSettings)> {
        Self::sources(repo, tree)?
            .into_iter()
            .find(|(o, r, _)| source_id(o, r) == id)
            .ok_or_else(|| StoreError::NotFound(format!("no imported source {id}")))
    }

    /// Imports the chosen skills from a previewed commit, each with an
    /// admin-confirmed type. Replaces nothing: a source already imported
    /// is updated through sync.
    pub fn import(
        &self,
        cfg: &ImportConfig,
        admin: &str,
        request: ImportRequest,
    ) -> Result<Vec<Published>> {
        let ImportRequest {
            url,
            commit,
            git_ref,
            token_secret,
            skills: choices,
        } = request;
        let (url, commit, choices) = (url.as_str(), commit.as_str(), &choices);
        let (owner, repo_name) = check_url(url, cfg)?;
        let id = source_id(&owner, &repo_name);
        let _write = self.lock();
        let repo = self.repo()?;
        let main = GitStore::main(&repo)?;
        let tree = main.tree()?;
        if Self::source_settings(&repo, &tree, &owner, &repo_name)?.is_some() {
            return Err(StoreError::Conflict {
                message: format!("{id} is already imported; use sync to update it"),
                current: None,
            });
        }
        let upstream = repo
            .find_reference(&upstream_ref(&id))
            .map_err(|_| StoreError::Refused("preview the repo first".into()))?
            .peel_to_commit()?;
        if upstream.id().to_string() != commit {
            return Err(StoreError::Conflict {
                message: "the repo changed since the preview; preview it again".into(),
                current: Some(upstream.id().to_string()),
            });
        }
        let found = candidates(&repo, upstream.id(), &id)?;
        let mut settings = SourceSettings {
            source: url.to_string(),
            r#ref: git_ref,
            token_secret,
            commit: commit.to_string(),
            skills: BTreeMap::new(),
        };
        let mut acknowledged = String::new();
        for c in &found {
            let chosen = choices.get(&c.name);
            let mut skill = ImportedSkill {
                path: c.path.clone(),
                ..Default::default()
            };
            if let Some(choice) = chosen {
                if !c.errors.is_empty() {
                    return Err(StoreError::Invalid(
                        c.errors
                            .iter()
                            .map(|e| format!("{}: {e}", c.name))
                            .collect(),
                    ));
                }
                skill.runs = Some(confirm_runs(&c.name, choice.runs.as_deref())?);
                acknowledged.push_str(&check_warnings(c, choice)?);
                skill.enabled = true;
                skill.triggers = choice.triggers.clone().filter(|t| !t.trim().is_empty());
                skill.requires = check_requires(&c.name, choice.requires.clone())?;
            }
            settings.skills.insert(c.name.clone(), skill);
        }
        if let Some(unknown) = choices.keys().find(|k| !settings.skills.contains_key(*k)) {
            return Err(StoreError::NotFound(format!(
                "the repo has no skill {unknown}"
            )));
        }
        let upstream_paths = walk(&repo, &upstream.tree()?)?;
        let root = copy_root(&owner, &repo_name);
        let mut update = TreeUpdateBuilder::new();
        for (path, blob) in &upstream_paths {
            update.upsert(format!("{root}/{path}"), *blob, FileMode::Blob);
        }
        let yaml =
            serde_yaml::to_string(&settings).map_err(|e| StoreError::Internal(e.to_string()))?;
        update.upsert(
            settings_path(&owner, &repo_name),
            repo.blob(yaml.as_bytes())?,
            FileMode::Blob,
        );
        let new_tree = update.create_updated(&repo, &tree)?;
        let sig = signature(admin)?;
        let message = format!(
            "Import {id} at {}\n\nAmoeba-Source: {url}\nAmoeba-Commit: {commit}\nAmoeba-Imported-By: {}\n{acknowledged}",
            &commit[..commit.len().min(12)],
            one_line(admin)
        );
        GitStore::commit_main(&repo, &main, new_tree, &sig, &sig, &message)?;
        self.imported_published(&repo).map(|all| {
            all.into_iter()
                .filter(|p| p.source.as_deref() == Some(&id))
                .collect()
        })
    }

    /// Live imported skills, for the catalog.
    pub(crate) fn imported_published(&self, repo: &Repository) -> Result<Vec<Published>> {
        let main = GitStore::main(repo)?;
        let tree = main.tree()?;
        let mut out = Vec::new();
        for (owner, repo_name, settings) in Self::sources(repo, &tree)? {
            let id = source_id(&owner, &repo_name);
            let root = copy_root(&owner, &repo_name);
            for (name, skill) in &settings.skills {
                let (true, Some(runs)) = (skill.enabled, skill.runs) else {
                    continue;
                };
                let dir = join(&root, &skill.path);
                let files = GitStore::files_in(repo, &tree, &dir)?;
                let Some(md) = files.iter().find(|f| f.path == "SKILL.md") else {
                    continue;
                };
                let Ok(meta) = parse_skill_md(&md.content) else {
                    continue;
                };
                let Some(version) = GitStore::history_at(repo, &dir)?.first().copied() else {
                    continue;
                };
                let triggers = match &skill.triggers {
                    Some(t) => t
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                    None => meta.triggers,
                };
                let requires = match &skill.requires {
                    Some(r) => r
                        .split(',')
                        .filter(|s| !s.trim().is_empty())
                        .filter_map(|e| parse_requirement(e).ok())
                        .collect(),
                    None => meta.requires,
                };
                out.push(Published {
                    id: format!("{id}_{name}"),
                    route: format!("imported/{id}/{name}"),
                    source: Some(id.clone()),
                    note: frontmatter_flag(&md.content, "disable-model-invocation")
                        .then(|| USER_INVOKED_NOTE.to_string()),
                    name: name.clone(),
                    version: version.to_string(),
                    description: meta.description,
                    triggers,
                    requires,
                    runs,
                    hash: content_hash(&files),
                    files: files.into_iter().map(|f| f.path).collect(),
                    published_at: repo.find_commit(version)?.time().seconds(),
                    // Imported sandbox skills are refused, so none has scripts.
                    scripts: Default::default(),
                });
            }
        }
        Ok(out)
    }

    /// Reads an imported skill or one of its files. A relative link such
    /// as `../to-spec/SKILL.md` resolves inside the same imported repo;
    /// a file that belongs to another skill is refused with that skill's
    /// tool, so the gateway checks the caller's access to it.
    pub fn read_imported(
        &self,
        id: &str,
        name: &str,
        version: Option<&str>,
        file: Option<&str>,
    ) -> Result<(SkillVersion, Option<SkillFile>)> {
        let repo = self.repo()?;
        let tree = GitStore::main(&repo)?.tree()?;
        let not_found = || StoreError::NotFound(format!("no published skill {name} from {id}"));
        let (owner, repo_name, settings) =
            Self::find_source(&repo, &tree, id).map_err(|_| not_found())?;
        let skill = settings
            .skills
            .get(name)
            .filter(|s| s.enabled && s.runs.is_some())
            .ok_or_else(not_found)?;
        let root = copy_root(&owner, &repo_name);
        let dir = join(&root, &skill.path);
        let history = GitStore::history_at(&repo, &dir)?;
        let live = *history.first().ok_or_else(not_found)?;
        let at = match version {
            None => live,
            Some(v) => GitStore::resolve_version(&history, v).ok_or_else(|| {
                StoreError::NotFound(format!("{name} has no published version {v}"))
            })?,
        };
        let at_tree = repo.find_commit(at)?.tree()?;
        let files = GitStore::files_in(&repo, &at_tree, &dir)?;
        let version = SkillVersion {
            name: name.to_string(),
            version: at.to_string(),
            latest: at == live,
            files,
        };
        let Some(file) = file else {
            return Ok((version, None));
        };
        let Some(target) = resolve_link(&skill.path, file) else {
            return Err(StoreError::Refused(
                "that file is outside this imported repo".into(),
            ));
        };
        // Which skill owns the file? The deepest skill folder containing it.
        let owner_skill = settings
            .skills
            .iter()
            .filter(|(_, s)| s.path.is_empty() || target.starts_with(&format!("{}/", s.path)))
            .max_by_key(|(_, s)| s.path.len());
        if let Some((other, _)) = owner_skill
            && other != name
        {
            return Err(StoreError::Refused(format!(
                "that file belongs to the skill {other}; read it with the tool amoeba-skills__{}",
                tool_name(id, other)
            )));
        }
        let full = join(&root, &target);
        let blob = GitStore::entry_id(&at_tree, &full)
            .ok_or_else(|| StoreError::NotFound(format!("no file {file}")))?;
        let content = text(&repo, blob)
            .ok_or_else(|| StoreError::Refused(format!("{file} is not a text file")))?;
        Ok((
            version,
            Some(SkillFile {
                path: target,
                content,
            }),
        ))
    }

    /// Fetches the source again into its upstream ref. Nothing goes live.
    pub fn sync(&self, cfg: &ImportConfig, id: &str) -> Result<Pending> {
        let (url, git_ref, secret) = {
            let repo = self.repo()?;
            let tree = GitStore::main(&repo)?.tree()?;
            let (_, _, s) = Self::find_source(&repo, &tree, id)?;
            (s.source, s.r#ref, s.token_secret)
        };
        check_url(&url, cfg)?;
        let token = token_for(secret.as_deref())?;
        fetch(
            self.path(),
            &url,
            git_ref.as_deref().unwrap_or("HEAD"),
            &upstream_ref(id),
            token.as_deref(),
            cfg,
        )?;
        self.pending(id)
    }

    /// The combined diff between the live copy and the last fetch.
    pub fn pending(&self, id: &str) -> Result<Pending> {
        let repo = self.repo()?;
        let tree = GitStore::main(&repo)?.tree()?;
        let (owner, repo_name, settings) = Self::find_source(&repo, &tree, id)?;
        let upstream = repo
            .find_reference(&upstream_ref(id))
            .ok()
            .and_then(|r| r.peel_to_commit().ok());
        let mut out = Pending {
            id: id.to_string(),
            live_commit: settings.commit.clone(),
            upstream_commit: upstream.as_ref().map(|c| c.id().to_string()),
            history_rewritten: false,
            skills: Vec::new(),
        };
        let Some(upstream) = upstream else {
            return Ok(out);
        };
        let live = Oid::from_str(&settings.commit)?;
        if upstream.id() == live {
            return Ok(out);
        }
        out.history_rewritten = !repo
            .graph_descendant_of(upstream.id(), live)
            .unwrap_or(false);
        let root = copy_root(&owner, &repo_name);
        let new_paths = walk(&repo, &upstream.tree()?)?;
        let new_dirs = skill_dirs(&new_paths);
        let found = candidates(&repo, upstream.id(), id)?;
        for c in &found {
            let new_files = skill_files(&repo, &new_paths, &c.path, &new_dirs);
            let known = settings.skills.get(&c.name);
            let old_files = match known {
                Some(s) => GitStore::files_in(&repo, &tree, &join(&root, &s.path))?,
                None => Vec::new(),
            };
            let files = diff(&old_files, &new_files);
            if files.is_empty() && known.is_some() {
                continue;
            }
            let mut needs = Vec::new();
            let old_meta = old_files
                .iter()
                .find(|f| f.path == "SKILL.md")
                .and_then(|f| parse_skill_md(&f.content).ok());
            let new_meta = new_files
                .iter()
                .find(|f| f.path == "SKILL.md")
                .and_then(|f| parse_skill_md(&f.content).ok());
            if known.is_none() {
                needs.push("new skill".to_string());
            }
            if !c.errors.is_empty() {
                needs.push(format!("fails validation: {}", c.errors.join("; ")));
            }
            if old_meta.as_ref().map(|m| &m.requires) != new_meta.as_ref().map(|m| &m.requires)
                && known.is_some()
            {
                needs.push("requires changed".into());
            }
            if scripts(&old_files) != scripts(&new_files) {
                needs.push("scripts added or changed".into());
            }
            if known.is_some() && suggest_type(&old_files) != suggest_type(&new_files) {
                needs.push("suggested type changed".into());
            }
            if let Some(kinds) = new_warnings(&old_files, &c.warnings) {
                needs.push(format!("new warnings: {kinds}"));
            }
            out.skills.push(PendingSkill {
                name: c.name.clone(),
                path: c.path.clone(),
                change: if known.is_some() { "changed" } else { "new" },
                enabled: known.is_some_and(|s| s.enabled),
                held: known.is_some_and(|s| s.held),
                needs_review: needs,
                warnings: c.warnings.clone(),
                files,
            });
        }
        for (name, s) in &settings.skills {
            if !found.iter().any(|c| &c.name == name) {
                out.skills.push(PendingSkill {
                    name: name.clone(),
                    path: s.path.clone(),
                    change: "deleted",
                    enabled: s.enabled,
                    held: s.held,
                    needs_review: vec![
                        "deleted or renamed upstream; archive it after checking".into(),
                    ],
                    warnings: Vec::new(),
                    files: Vec::new(),
                });
            }
        }
        Ok(out)
    }

    /// Publishes the last fetch for the chosen skills; the others keep
    /// their live copy. Each chosen skill needs a confirmed type.
    pub fn publish_update(
        &self,
        admin: &str,
        id: &str,
        choices: &BTreeMap<String, Choice>,
    ) -> Result<Pending> {
        let _write = self.lock();
        let repo = self.repo()?;
        let main = GitStore::main(&repo)?;
        let tree = main.tree()?;
        let (owner, repo_name, mut settings) = Self::find_source(&repo, &tree, id)?;
        let upstream = repo
            .find_reference(&upstream_ref(id))
            .map_err(|_| StoreError::Refused("sync first".into()))?
            .peel_to_commit()?;
        let pending = self.pending(id)?;
        if pending.history_rewritten && !choices.values().any(|c| c.release) {
            return Err(StoreError::Refused(
                "upstream history was rewritten; publish only with release: true after checking"
                    .into(),
            ));
        }
        let root = copy_root(&owner, &repo_name);
        let new_paths = walk(&repo, &upstream.tree()?)?;
        let new_dirs = skill_dirs(&new_paths);
        let found = candidates(&repo, upstream.id(), id)?;
        let mut update = TreeUpdateBuilder::new();
        let mut acknowledged = String::new();
        for (name, choice) in choices {
            let p = pending
                .skills
                .iter()
                .find(|s| &s.name == name)
                .ok_or_else(|| StoreError::NotFound(format!("{name} has no pending update")))?;
            if p.change == "deleted" {
                return Err(StoreError::Refused(format!(
                    "{name} was deleted upstream; archive it instead"
                )));
            }
            let c = found
                .iter()
                .find(|c| &c.name == name)
                .expect("pending skills come from candidates");
            if !c.errors.is_empty() {
                return Err(StoreError::Invalid(
                    c.errors.iter().map(|e| format!("{name}: {e}")).collect(),
                ));
            }
            let entry = settings.skills.entry(name.clone()).or_default();
            if entry.held && !choice.release {
                return Err(StoreError::Refused(format!(
                    "{name} was rolled back; pass release: true to publish this update"
                )));
            }
            let runs = confirm_runs(name, choice.runs.as_deref())?;
            acknowledged.push_str(&check_warnings(c, choice)?);
            // Replace the live folder with the new one.
            let dir = join(&root, &c.path);
            let new_files = skill_files(&repo, &new_paths, &c.path, &new_dirs);
            let incoming: BTreeSet<String> =
                new_files.iter().map(|f| join(&dir, &f.path)).collect();
            let live_dir = join(&root, &entry.path);
            for old in GitStore::files_in(&repo, &tree, &live_dir)? {
                let path = join(&live_dir, &old.path);
                if !incoming.contains(&path) {
                    update.remove(path);
                }
            }
            for f in new_files {
                let blob = repo.blob(f.content.as_bytes())?;
                update.upsert(join(&dir, &f.path), blob, FileMode::Blob);
            }
            entry.path = c.path.clone();
            entry.enabled = true;
            entry.held = false;
            entry.runs = Some(runs);
            if choice.triggers.is_some() {
                entry.triggers = choice.triggers.clone().filter(|t| !t.trim().is_empty());
            }
            if choice.requires.is_some() {
                entry.requires = check_requires(name, choice.requires.clone())?;
            }
        }
        // Shared files outside every skill (LICENSE, README) follow the
        // newest publish.
        for (path, blob) in &new_paths {
            if !new_dirs
                .iter()
                .any(|d| d.is_empty() || path.starts_with(&format!("{d}/")))
            {
                update.upsert(format!("{root}/{path}"), *blob, FileMode::Blob);
            }
        }
        if choices.len()
            == pending
                .skills
                .iter()
                .filter(|s| s.change != "deleted")
                .count()
        {
            settings.commit = upstream.id().to_string();
        }
        let yaml =
            serde_yaml::to_string(&settings).map_err(|e| StoreError::Internal(e.to_string()))?;
        update.upsert(
            settings_path(&owner, &repo_name),
            repo.blob(yaml.as_bytes())?,
            FileMode::Blob,
        );
        let new_tree = update.create_updated(&repo, &tree)?;
        let sig = signature(admin)?;
        let names: Vec<&str> = choices.keys().map(String::as_str).collect();
        let message = format!(
            "Update {id}: {}\n\nAmoeba-Source-Commit: {}\nAmoeba-Published-By: {}\n{acknowledged}",
            names.join(", "),
            upstream.id(),
            one_line(admin)
        );
        GitStore::commit_main(&repo, &main, new_tree, &sig, &sig, &message)?;
        drop(_write);
        self.pending(id)
    }

    /// Restores an older published version of an imported skill and holds
    /// it, so the next sync does not bring the rolled-back version back.
    pub fn rollback_imported(
        &self,
        admin: &str,
        id: &str,
        name: &str,
        version: &str,
    ) -> Result<()> {
        let _write = self.lock();
        let repo = self.repo()?;
        let main = GitStore::main(&repo)?;
        let tree = main.tree()?;
        let (owner, repo_name, mut settings) = Self::find_source(&repo, &tree, id)?;
        let skill = settings
            .skills
            .get_mut(name)
            .filter(|s| s.enabled)
            .ok_or_else(|| StoreError::NotFound(format!("no published skill {name} from {id}")))?;
        let dir = join(&copy_root(&owner, &repo_name), &skill.path);
        let history = GitStore::history_at(&repo, &dir)?;
        let at = GitStore::resolve_version(&history, version).ok_or_else(|| {
            StoreError::NotFound(format!("{name} has no published version {version}"))
        })?;
        if Some(&at) == history.first() {
            return Err(StoreError::Refused(format!(
                "{version} is already the live version"
            )));
        }
        let old = GitStore::files_in(&repo, &repo.find_commit(at)?.tree()?, &dir)?;
        let mut update = TreeUpdateBuilder::new();
        let keep: BTreeSet<&str> = old.iter().map(|f| f.path.as_str()).collect();
        for f in GitStore::files_in(&repo, &tree, &dir)? {
            if !keep.contains(f.path.as_str()) {
                update.remove(join(&dir, &f.path));
            }
        }
        for f in &old {
            update.upsert(
                join(&dir, &f.path),
                repo.blob(f.content.as_bytes())?,
                FileMode::Blob,
            );
        }
        skill.held = true;
        let yaml =
            serde_yaml::to_string(&settings).map_err(|e| StoreError::Internal(e.to_string()))?;
        update.upsert(
            settings_path(&owner, &repo_name),
            repo.blob(yaml.as_bytes())?,
            FileMode::Blob,
        );
        let new_tree = update.create_updated(&repo, &tree)?;
        let sig = signature(admin)?;
        let message = format!(
            "Roll back {id}/{name} to {}\n\nAmoeba-Rolled-Back-By: {}\n",
            &at.to_string()[..12],
            one_line(admin)
        );
        GitStore::commit_main(&repo, &main, new_tree, &sig, &sig, &message)?;
        Ok(())
    }
}

/// Script files with their content, to tell whether any changed.
fn scripts(files: &[SkillFile]) -> Vec<(String, String)> {
    let names = script_files(files);
    files
        .iter()
        .filter(|f| names.contains(&f.path))
        .map(|f| (f.path.clone(), f.content.clone()))
        .collect()
}

/// Refuses a chosen skill with warnings the admin did not acknowledge;
/// returns the commit trailer that records the acknowledgement.
fn check_warnings(c: &Candidate, choice: &Choice) -> Result<String> {
    if c.warnings.is_empty() {
        return Ok(String::new());
    }
    let kinds = crate::validate::warning_kinds(&c.warnings).join(", ");
    if !choice.acknowledge_warnings {
        return Err(StoreError::Refused(format!(
            "{} has {} warning(s) ({kinds}); read them and choose it with acknowledge_warnings: true",
            c.name,
            c.warnings.len()
        )));
    }
    Ok(format!(
        "Amoeba-Acknowledged-Warnings: {}: {kinds}\n",
        c.name
    ))
}

/// The kinds of warnings in the new version that the live one did not
/// have, compared by kind, file and text so moved lines do not count.
// @lat: [[skills#Instructions that generate code#Sync flags new warnings]]
fn new_warnings(old_files: &[SkillFile], new: &[crate::validate::Warning]) -> Option<String> {
    let old: BTreeSet<_> = crate::validate::instruction_warnings(old_files)
        .into_iter()
        .map(|w| (w.kind, w.path, w.excerpt))
        .collect();
    let added: Vec<_> = new
        .iter()
        .filter(|w| !old.contains(&(w.kind, w.path.clone(), w.excerpt.clone())))
        .cloned()
        .collect();
    (!added.is_empty()).then(|| crate::validate::warning_kinds(&added).join(", "))
}

fn confirm_runs(name: &str, runs: Option<&str>) -> Result<Runs> {
    match runs.and_then(Runs::parse) {
        Some(Runs::Sandbox) => Err(StoreError::Refused(format!(
            "{name}: sandbox skills are not supported yet"
        ))),
        Some(r) => Ok(r),
        None => Err(StoreError::Invalid(vec![format!(
            "{name}: confirm the type, chat or workspace"
        )])),
    }
}

fn check_requires(name: &str, requires: Option<String>) -> Result<Option<String>> {
    let Some(r) = requires.filter(|r| !r.trim().is_empty()) else {
        return Ok(None);
    };
    let errors: Vec<String> = r
        .split(',')
        .filter(|e| !e.trim().is_empty())
        .filter_map(|e| parse_requirement(e).err())
        .map(|e| format!("{name}: {e}"))
        .collect();
    if errors.is_empty() {
        Ok(Some(r))
    } else {
        Err(StoreError::Invalid(errors))
    }
}

fn join(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (_, true) => a.to_string(),
        _ => format!("{a}/{b}"),
    }
}

/// Resolves `file`, relative to the skill folder `dir`, to a path in the
/// repo. `None` if it leaves the repo or has hidden or empty parts.
pub fn resolve_link(dir: &str, file: &str) -> Option<String> {
    if file.starts_with('/') || file.contains('\\') || file.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in file.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    let path = parts.join("/");
    is_safe_path(&path).then_some(path)
}

fn diff(old: &[SkillFile], new: &[SkillFile]) -> Vec<crate::store::FileChange> {
    use crate::store::FileChange;
    let o: BTreeMap<_, _> = old.iter().map(|f| (&f.path, &f.content)).collect();
    let n: BTreeMap<_, _> = new.iter().map(|f| (&f.path, &f.content)).collect();
    let mut out = Vec::new();
    for (p, c) in &n {
        match o.get(p) {
            None => out.push(FileChange {
                path: (*p).clone(),
                change: "added",
                old: None,
                new: Some((*c).clone()),
            }),
            Some(b) if b != c => out.push(FileChange {
                path: (*p).clone(),
                change: "modified",
                old: Some((*b).clone()),
                new: Some((*c).clone()),
            }),
            _ => {}
        }
    }
    for (p, c) in &o {
        if !n.contains_key(p) {
            out.push(FileChange {
                path: (*p).clone(),
                change: "deleted",
                old: Some((*c).clone()),
                new: None,
            });
        }
    }
    out
}
