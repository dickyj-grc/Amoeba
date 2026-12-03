//! App files: folders Amoeba keeps for an app and mounts read-only into its
//! container (scripts, SQL definitions, prompts).
//!
//! Each folder lives at `<config dir>/files/<app>/<mount id>/`. The `files`
//! root is `0700`, so the files' `0644` (the container's user must read them)
//! does not open them to other users of the host. Every change is appended to
//! `<config dir>/audit/files.jsonl`.
// @lat: [[deploy#App files]]

use crate::config::schema::FileMount;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// A folder's size limit when the manifest sets none.
pub const DEFAULT_MAX_BYTES: u64 = 1024 * 1024;
/// The largest `max_bytes` a manifest may ask for.
pub const MAX_BYTES_LIMIT: u64 = 64 * 1024 * 1024;
/// Most `files` entries per app.
pub const MAX_MOUNTS: usize = 8;
/// Most files in one folder.
pub const MAX_FILES: usize = 1000;
/// Deepest folder nesting inside a mount.
const MAX_DEPTH: usize = 8;

/// Paths an app's files may not be mounted on or under: the kernel's, and
/// the writable scratch space a read-only root keeps.
const RESERVED: [&str; 6] = ["/proc", "/sys", "/dev", "/tmp", "/run", "/var/tmp"];

/// A file name part: letters, digits, `_`, `-` and `.`, not starting with
/// `.` (no `..`, and no hidden files: temporary writes start with `.`).
fn is_safe_part(part: &str) -> bool {
    !part.is_empty()
        && part.len() <= 128
        && !part.starts_with('.')
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// A mount path part: like [`is_safe_part`], but a leading `.` is fine
/// (`/root/.ollama`, `~/.cache`); only `.` and `..` are refused.
fn is_safe_mount_part(part: &str) -> bool {
    part != "."
        && part != ".."
        && !part.is_empty()
        && part.len() <= 128
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Checks a mount path: absolute, plain parts, not `/` or a reserved path.
pub fn validate_mount(mount: &str) -> Result<(), String> {
    let Some(rest) = mount.strip_prefix('/') else {
        return Err(format!("files mount '{mount}' must be an absolute path"));
    };
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() {
        return Err("files cannot be mounted on /".into());
    }
    if mount.len() > 128 || !rest.split('/').all(is_safe_mount_part) {
        return Err(format!(
            "mount '{mount}' may use only letters, digits, '_', '-' and '.' in each part, and no '.' or '..'"
        ));
    }
    let normalized = format!("/{rest}");
    if let Some(reserved) = RESERVED
        .iter()
        .find(|r| normalized == **r || normalized.starts_with(&format!("{r}/")))
    {
        return Err(format!("files cannot be mounted on or under {reserved}"));
    }
    Ok(())
}

/// Checks a manifest's `files` list: count, mount paths, distinct folder
/// names, size limits and seed folder names.
pub fn validate_manifest_files(files: &[crate::apps::schema::AppFiles]) -> Result<(), String> {
    if files.len() > MAX_MOUNTS {
        return Err(format!("at most {MAX_MOUNTS} files entries"));
    }
    let mut ids = std::collections::HashSet::new();
    for entry in files {
        validate_mount(&entry.mount)?;
        let id = entry.to_mount().id();
        if !ids.insert(id.clone()) {
            return Err(format!(
                "files mount '{}' clashes with another entry (both are stored as '{id}')",
                entry.mount
            ));
        }
        if let Some(max) = entry.max_bytes
            && !(1..=MAX_BYTES_LIMIT).contains(&max)
        {
            return Err(format!(
                "files max_bytes must be between 1 and {MAX_BYTES_LIMIT}"
            ));
        }
        if let Some(seed) = &entry.seed {
            validate_path(seed).map_err(|e| format!("files seed: {e}"))?;
        }
    }
    Ok(())
}

/// Checks a manifest's `data` folders: count, mount paths, distinct folder
/// names, and no mount on, inside or around another `files` or `data` one.
pub fn validate_data(
    data: &[crate::config::schema::DataMount],
    files: &[String],
) -> Result<(), String> {
    if data.len() > MAX_MOUNTS {
        return Err(format!("at most {MAX_MOUNTS} data entries"));
    }
    let mut ids = std::collections::HashSet::new();
    let mut paths: Vec<String> = files.iter().map(|m| normalize(m)).collect();
    for entry in data {
        validate_mount(&entry.mount)?;
        if !ids.insert(entry.id()) {
            return Err(format!(
                "data mount '{}' clashes with another entry (both are stored as '{}')",
                entry.mount,
                entry.id()
            ));
        }
        let path = normalize(&entry.mount);
        if let Some(other) = paths.iter().find(|p| nested(p, &path)) {
            return Err(format!(
                "data mount '{}' overlaps the mount '{other}'",
                entry.mount
            ));
        }
        paths.push(path);
    }
    Ok(())
}

fn normalize(mount: &str) -> String {
    format!("/{}", mount.trim_matches('/'))
}

/// Whether one path is the other or inside it.
fn nested(a: &str, b: &str) -> bool {
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

/// Creates a data folder: its root (`data` or `cache`) owner-only, the
/// folder itself writable by any user, since the container's user (an
/// image's own, 65534, or root) must write to it.
pub fn ensure_data_dir(root: &Path, dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(root)?;
    set_mode(root, 0o700)?;
    fs::create_dir_all(dir)?;
    set_mode(dir, 0o777)
}

/// Checks a file path relative to its folder and splits it into parts.
pub fn validate_path(path: &str) -> Result<Vec<&str>, String> {
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    if path.len() > 512 || parts.len() > MAX_DEPTH || !parts.iter().all(|p| is_safe_part(p)) {
        return Err(format!(
            "invalid file path '{path}': use up to {MAX_DEPTH} parts of letters, digits, '_', '-' and '.', none starting with '.'"
        ));
    }
    Ok(parts)
}

/// Where all app files live: `<config dir>/files`.
pub fn files_root(config_dir: &Path) -> PathBuf {
    config_dir.join("files")
}

/// One app's folder for one mount.
pub fn mount_dir(root: &Path, app: &str, mount: &FileMount) -> PathBuf {
    root.join(app).join(mount.id())
}

/// The size limit for a mount.
pub fn limit(mount: &FileMount) -> u64 {
    mount.max_bytes.unwrap_or(DEFAULT_MAX_BYTES)
}

/// Creates the root (`0700`) and a mount's folder (`0755`, so the container's
/// user can read it).
pub fn ensure_dir(root: &Path, dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(root)?;
    set_mode(root, 0o700)?;
    fs::create_dir_all(dir)?;
    // Intermediate folders (the app's) need o+x too.
    let mut current = dir.to_path_buf();
    while current != root {
        set_mode(&current, 0o755)?;
        if !current.pop() {
            break;
        }
    }
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

/// SHA-256 of a file's bytes, as hex.
pub fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// One file in a folder.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

/// The files in a folder, sorted by path. Hidden entries (temporary writes)
/// are skipped. A missing folder is empty.
pub fn list(dir: &Path) -> std::io::Result<Vec<FileEntry>> {
    let mut entries = Vec::new();
    if !dir.exists() {
        return Ok(entries);
    }
    for entry in walkdir::WalkDir::new(dir)
        .min_depth(1)
        .into_iter()
        .filter_entry(|e| !e.file_name().to_string_lossy().starts_with('.'))
    {
        let entry = entry.map_err(std::io::Error::other)?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(dir)
            .map_err(std::io::Error::other)?
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = fs::read(entry.path())?;
        entries.push(FileEntry {
            path: rel,
            size: bytes.len() as u64,
            sha256: sha256(&bytes),
        });
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

/// Reads one file.
pub fn read(dir: &Path, path: &str) -> Result<Vec<u8>, FilesError> {
    let parts = validate_path(path).map_err(FilesError::Invalid)?;
    let full = parts.iter().fold(dir.to_path_buf(), |p, part| p.join(part));
    match fs::read(&full) {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(FilesError::NotFound(path.to_string()))
        }
        Err(e) => Err(FilesError::Io(e)),
    }
}

#[derive(Debug)]
pub enum FilesError {
    Invalid(String),
    NotFound(String),
    TooLarge(String),
    Io(std::io::Error),
}

impl std::fmt::Display for FilesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FilesError::Invalid(m) | FilesError::TooLarge(m) => f.write_str(m),
            FilesError::NotFound(p) => write!(f, "no file '{p}'"),
            FilesError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<std::io::Error> for FilesError {
    fn from(e: std::io::Error) -> Self {
        FilesError::Io(e)
    }
}

/// Writes one file, replacing it in a single rename so the app never reads
/// half of it. Returns the hashes before (if it existed) and after. Refused
/// when the folder would exceed `limit` bytes or [`MAX_FILES`] files.
pub fn write(
    root: &Path,
    dir: &Path,
    path: &str,
    bytes: &[u8],
    limit: u64,
) -> Result<(Option<String>, String), FilesError> {
    let parts = validate_path(path).map_err(FilesError::Invalid)?;
    let existing = list(dir)?;
    let path = parts.join("/");
    let before = existing.iter().find(|e| e.path == path);
    let others: u64 = existing
        .iter()
        .filter(|e| e.path != path)
        .map(|e| e.size)
        .sum();
    if others + bytes.len() as u64 > limit {
        return Err(FilesError::TooLarge(format!(
            "the folder would hold {} bytes; its limit is {limit}",
            others + bytes.len() as u64
        )));
    }
    if before.is_none() && existing.len() >= MAX_FILES {
        return Err(FilesError::TooLarge(format!(
            "the folder already holds {MAX_FILES} files"
        )));
    }
    let full = parts.iter().fold(dir.to_path_buf(), |p, part| p.join(part));
    let parent = full.parent().expect("a file path has a parent");
    ensure_dir(root, parent)?;
    if full.is_dir() {
        return Err(FilesError::Invalid(format!("'{path}' is a folder")));
    }
    let mut temp = tempfile::Builder::new()
        .prefix(".tmp")
        .tempfile_in(parent)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    set_mode(temp.path(), 0o644)?;
    temp.persist(&full).map_err(|e| FilesError::Io(e.error))?;
    Ok((before.map(|e| e.sha256.clone()), sha256(bytes)))
}

/// Deletes one file and any folders it leaves empty. Returns its hash.
pub fn delete(dir: &Path, path: &str) -> Result<String, FilesError> {
    let parts = validate_path(path).map_err(FilesError::Invalid)?;
    let full = parts.iter().fold(dir.to_path_buf(), |p, part| p.join(part));
    let bytes = match fs::read(&full) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(FilesError::NotFound(path.to_string()));
        }
        Err(e) => return Err(e.into()),
    };
    fs::remove_file(&full)?;
    let mut current = full.parent().map(Path::to_path_buf);
    while let Some(folder) = current {
        if folder == dir || fs::remove_dir(&folder).is_err() {
            break;
        }
        current = folder.parent().map(Path::to_path_buf);
    }
    Ok(sha256(&bytes))
}

/// The files a seed folder in a package holds, checked like files written
/// through the API: valid names, under `limit` bytes and [`MAX_FILES`].
pub fn seed_files(src: &Path, limit: u64) -> Result<Vec<(String, Vec<u8>)>, String> {
    if !src.is_dir() {
        return Err(format!(
            "files seed '{}' is not a folder in the package",
            src.display()
        ));
    }
    let mut files = Vec::new();
    let mut total = 0u64;
    for entry in walkdir::WalkDir::new(src).min_depth(1) {
        let entry = entry.map_err(|e| e.to_string())?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(src)
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .replace('\\', "/");
        validate_path(&rel).map_err(|e| format!("files seed: {e}"))?;
        let bytes = fs::read(entry.path()).map_err(|e| e.to_string())?;
        total += bytes.len() as u64;
        files.push((rel, bytes));
    }
    if total > limit {
        return Err(format!(
            "files seed '{}' holds {total} bytes; the limit is {limit}",
            src.display()
        ));
    }
    if files.len() > MAX_FILES {
        return Err(format!("files seed holds more than {MAX_FILES} files"));
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

/// One change to an app's files, as kept in the audit log.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuditRecord {
    /// Unix seconds.
    pub at: u64,
    /// Who made it: a user name, or `install` for seeded files.
    pub actor: String,
    pub app: String,
    /// The mount's folder name ([`FileMount::id`]).
    pub mount: String,
    pub path: String,
    /// `seed`, `put` or `delete`.
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

fn audit_path(config_dir: &Path) -> PathBuf {
    config_dir.join("audit").join("files.jsonl")
}

/// Appends one record. The log is `0600` in a `0700` folder.
pub fn append_audit(config_dir: &Path, record: &AuditRecord) -> std::io::Result<()> {
    let path = audit_path(config_dir);
    let folder = path.parent().expect("audit path has a parent");
    fs::create_dir_all(folder)?;
    set_mode(folder, 0o700)?;
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    let mut line = serde_json::to_string(record).map_err(std::io::Error::other)?;
    line.push('\n');
    file.write_all(line.as_bytes())
}

/// An app's records, oldest first, at most the last `max`.
pub fn read_audit(config_dir: &Path, app: &str, max: usize) -> std::io::Result<Vec<AuditRecord>> {
    let text = match fs::read_to_string(audit_path(config_dir)) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut records: Vec<AuditRecord> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<AuditRecord>(line).ok())
        .filter(|r| r.app == app)
        .collect();
    let skip = records.len().saturating_sub(max);
    Ok(records.split_off(skip))
}

/// Unix seconds now.
pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mount(path: &str) -> FileMount {
        FileMount {
            mount: path.into(),
            description: String::new(),
            max_bytes: Some(10),
        }
    }

    #[test]
    fn mount_paths_must_be_plain_and_not_reserved() {
        for ok in ["/scripts", "/app/sql", "/etc/myapp", "/data/v1.2"] {
            assert!(validate_mount(ok).is_ok(), "{ok}");
        }
        for bad in [
            "scripts", "/", "/proc", "/proc/x", "/tmp/x", "/run", "/a/../b", "/a/./b", "/a b",
            "/a//b",
        ] {
            assert!(validate_mount(bad).is_err(), "{bad}");
        }
        assert_eq!(mount("/app/sql").id(), "app-sql");
    }

    #[test]
    fn file_paths_cannot_leave_the_folder() {
        assert_eq!(validate_path("a/b.js").unwrap(), vec!["a", "b.js"]);
        for bad in ["../x", "a/../../x", ".env", "a/.tmp1", "", "a//b", "a\\b"] {
            assert!(validate_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn writes_replace_whole_files_within_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let root = files_root(tmp.path());
        let dir = mount_dir(&root, "app", &mount("/scripts"));
        let (before, after) = write(&root, &dir, "sub/a.js", b"12345", 10).unwrap();
        assert_eq!(before, None);
        assert_eq!(after, sha256(b"12345"));
        let (before, _) = write(&root, &dir, "sub/a.js", b"1234567890", 10).unwrap();
        assert_eq!(before.as_deref(), Some(sha256(b"12345").as_str()));
        // Replacing counts the new size only; a second file goes over.
        assert!(matches!(
            write(&root, &dir, "b.js", b"1", 10),
            Err(FilesError::TooLarge(_))
        ));
        assert_eq!(read(&dir, "sub/a.js").unwrap(), b"1234567890");
        let listed = list(&dir).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, "sub/a.js");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&root), 0o700);
            assert_eq!(mode(&dir), 0o755);
            assert_eq!(mode(&dir.join("sub/a.js")), 0o644);
        }
        delete(&dir, "sub/a.js").unwrap();
        assert!(!dir.join("sub").exists(), "empty folders are removed");
        assert!(matches!(
            delete(&dir, "sub/a.js"),
            Err(FilesError::NotFound(_))
        ));
    }

    #[test]
    fn seeds_are_checked_like_writes() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("seed/q")).unwrap();
        fs::write(tmp.path().join("seed/q/a.sql"), "select 1").unwrap();
        let files = seed_files(&tmp.path().join("seed"), 100).unwrap();
        assert_eq!(files, vec![("q/a.sql".to_string(), b"select 1".to_vec())]);
        assert!(seed_files(&tmp.path().join("seed"), 3).is_err());
        fs::write(tmp.path().join("seed/.env"), "x").unwrap();
        assert!(seed_files(&tmp.path().join("seed"), 100).is_err());
        assert!(seed_files(&tmp.path().join("missing"), 100).is_err());
    }

    #[test]
    fn audit_keeps_each_apps_records() {
        let tmp = tempfile::tempdir().unwrap();
        for (app, path) in [("a", "1"), ("b", "2"), ("a", "3")] {
            append_audit(
                tmp.path(),
                &AuditRecord {
                    at: 1,
                    actor: "admin".into(),
                    app: app.into(),
                    mount: "scripts".into(),
                    path: path.into(),
                    action: "put".into(),
                    before: None,
                    after: Some("x".into()),
                },
            )
            .unwrap();
        }
        let records = read_audit(tmp.path(), "a", 10).unwrap();
        assert_eq!(
            records.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
            ["1", "3"]
        );
        assert_eq!(read_audit(tmp.path(), "a", 1).unwrap()[0].path, "3");
    }
}
