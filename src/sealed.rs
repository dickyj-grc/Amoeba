//! Encryption of the keys Amoeba keeps: apps' secrets in `secrets/` and the
//! refresh tokens in `idp_sessions.json`.
//!
//! The encryption key is a file outside the state directory, named by
//! [`KEY_FILE_ENV`]; the Compose files give it a volume of its own. So a
//! copied state volume or a backup does not hold usable keys. It does not
//! stop someone with root on the host, who can read both. Without the
//! variable, files stay as they were, in plain text with mode `0600`.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// Path of the file with the encryption key.
pub const KEY_FILE_ENV: &str = "AMOEBA_ENCRYPTION_KEY_FILE";
/// Starts every encrypted value: `amoeba-sealed:1:<key id>:<base64>`.
const PREFIX: &str = "amoeba-sealed:1:";
const NONCE_BYTES: usize = 24;
/// The file, next to the catalog, that [`crate::auth::idp_sessions`] keeps.
pub const IDP_SESSIONS: &str = "idp_sessions.json";

struct Key {
    /// Public: says which key a value needs, and tells nothing about it.
    id: String,
    cipher: XChaCha20Poly1305,
}

/// The keys of the key file, one per line in hex. The first encrypts; the
/// others only open what was encrypted before the key was replaced.
pub struct KeyRing(Vec<Key>);

impl std::fmt::Debug for KeyRing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|k| &k.id))
            .finish()
    }
}

impl KeyRing {
    pub fn parse(text: &str) -> Result<Self, String> {
        let keys = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|line| {
                let bytes = from_hex(line).ok_or("each line must be 64 hex characters")?;
                let id = Sha256::new()
                    .chain_update(b"amoeba encryption key id")
                    .chain_update(bytes)
                    .finalize();
                Ok(Key {
                    id: to_hex(&id[..4]),
                    cipher: XChaCha20Poly1305::new(&bytes.into()),
                })
            })
            .collect::<Result<Vec<_>, &str>>()?;
        if keys.is_empty() {
            return Err("it holds no key".into());
        }
        Ok(Self(keys))
    }

    /// The ID of the key that encrypts.
    pub fn current(&self) -> &str {
        &self.0[0].id
    }

    /// Encrypts `value` for the place `name`. It opens only under that name,
    /// so one app's key cannot be put in the place of another's.
    pub fn seal(&self, name: &str, value: &[u8]) -> String {
        let key = &self.0[0];
        let mut nonce = [0u8; NONCE_BYTES];
        OsRng.fill_bytes(&mut nonce);
        let payload = Payload {
            msg: value,
            aad: name.as_bytes(),
        };
        let sealed = key
            .cipher
            .encrypt(&XNonce::from(nonce), payload)
            .expect("encrypting in memory does not fail");
        let mut bytes = nonce.to_vec();
        bytes.extend(sealed);
        format!("{PREFIX}{}:{}", key.id, BASE64.encode(bytes))
    }

    fn open(&self, name: &str, sealed: &str) -> Result<Vec<u8>, String> {
        let (id, data) = parts(sealed).ok_or_else(|| format!("{name} is damaged"))?;
        let key = self.0.iter().find(|k| k.id == id).ok_or_else(|| {
            format!("{name} was encrypted with key {id}, which the key file does not have")
        })?;
        let bytes = BASE64
            .decode(data)
            .ok()
            .filter(|b| b.len() > NONCE_BYTES)
            .ok_or_else(|| format!("{name} is damaged"))?;
        let (nonce, sealed) = bytes.split_at(NONCE_BYTES);
        let nonce: [u8; NONCE_BYTES] = nonce.try_into().expect("split there");
        let payload = Payload {
            msg: sealed,
            aad: name.as_bytes(),
        };
        key.cipher
            .decrypt(&XNonce::from(nonce), payload)
            .map_err(|_| format!("{name} was changed or belongs in another place"))
    }
}

fn parts(text: &str) -> Option<(&str, &str)> {
    text.trim().strip_prefix(PREFIX)?.split_once(':')
}

pub fn is_sealed(text: &str) -> bool {
    text.starts_with(PREFIX)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// A new key for a key file.
pub fn new_key() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    to_hex(&bytes)
}

static RING: OnceLock<KeyRing> = OnceLock::new();

/// This process's keys; `None` when encryption is off.
pub fn ring() -> Option<&'static KeyRing> {
    RING.get()
}

/// What to write to disk for `value` at the place `name`.
pub fn seal(name: &str, value: &str) -> String {
    seal_with(ring(), name, value)
}

fn seal_with(ring: Option<&KeyRing>, name: &str, value: &str) -> String {
    match ring {
        Some(ring) => ring.seal(name, value.as_bytes()),
        None => value.to_string(),
    }
}

/// The value of what is on disk at `name`. Plain text is taken as it is: an
/// operator may put a file there by hand, and the next start encrypts it.
pub fn open(name: &str, stored: &str) -> Result<String, String> {
    open_with(ring(), name, stored)
}

fn open_with(ring: Option<&KeyRing>, name: &str, stored: &str) -> Result<String, String> {
    if !is_sealed(stored) {
        return Ok(stored.to_string());
    }
    let ring =
        ring.ok_or_else(|| format!("{name} is encrypted, and there is no encryption key"))?;
    String::from_utf8(ring.open(name, stored)?).map_err(|_| format!("{name} is not text"))
}

/// The name of the secret at `<app>/<key>`, however the reference is spelled.
pub fn secret_name(reference: &str) -> String {
    Path::new(reference)
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Every file that may hold an encrypted value, with its name.
fn places(state_dir: &Path) -> Result<Vec<(PathBuf, String)>, String> {
    let mut out = Vec::new();
    let sessions = state_dir.join(IDP_SESSIONS);
    if sessions.is_file() {
        out.push((sessions, IDP_SESSIONS.to_string()));
    }
    let root = state_dir.join("secrets");
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot read {}: {e}", dir.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            let path = entry.path();
            // A folder with a leading dot is an install that did not finish.
            if kind.is_dir() && !entry.file_name().to_string_lossy().starts_with('.') {
                stack.push(path);
            } else if kind.is_file() {
                let below = path.strip_prefix(&root).unwrap_or(&path);
                let name = secret_name(&below.to_string_lossy());
                out.push((path, name));
            }
        }
    }
    Ok(out)
}

/// The names of apps' saved secrets, `<app>/<key>`.
pub fn secret_names(state_dir: &Path) -> Result<Vec<String>, String> {
    Ok(secrets_with_times(state_dir)?
        .into_iter()
        .map(|(name, _)| name)
        .collect())
}

/// The same, with when each was last written (Unix seconds).
pub fn secrets_with_times(state_dir: &Path) -> Result<Vec<(String, Option<u64>)>, String> {
    Ok(places(state_dir)?
        .into_iter()
        .filter(|(_, name)| name != IDP_SESSIONS)
        .map(|(path, name)| {
            let changed = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs());
            (name, changed)
        })
        .collect())
}

/// What a state directory holds.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Census {
    pub sealed: usize,
    pub plain: usize,
    /// Encrypted ones the keys at hand do not open, by reason.
    pub closed: Vec<String>,
}

/// Counts without writing. Files that are not text are left out.
pub fn census(state_dir: &Path, ring: Option<&KeyRing>) -> Result<Census, String> {
    let mut census = Census::default();
    for (path, name) in places(state_dir)? {
        let Ok(stored) = std::fs::read_to_string(&path) else {
            continue;
        };
        if !is_sealed(&stored) {
            census.plain += 1;
            continue;
        }
        census.sealed += 1;
        if let Err(why) = open_with(ring, &name, &stored) {
            census.closed.push(why);
        }
    }
    Ok(census)
}

/// The key file [`KEY_FILE_ENV`] names.
pub fn key_file() -> Option<PathBuf> {
    std::env::var_os(KEY_FILE_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The keys in `file`, or `None` when there is no such file.
pub fn read_key_file(file: &Path) -> Result<Option<KeyRing>, String> {
    match std::fs::read_to_string(file) {
        Ok(text) => KeyRing::parse(&text)
            .map(Some)
            .map_err(|e| format!("the encryption key file {}: {e}", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", file.display())),
    }
}

/// Checks that the key opens everything `state_dir` holds, without writing.
/// Returns the keys; `None` when a first start would make one.
// @lat: [[secrets#Encryption at rest#A missing or wrong key]]
pub fn check(state_dir: &Path, key_file: &Path) -> Result<Option<KeyRing>, String> {
    let ring = read_key_file(key_file)?;
    let census = census(state_dir, ring.as_ref())?;
    if let Some(why) = census.closed.first() {
        return Err(format!(
            "{} of the saved keys cannot be opened ({why}). Nothing was changed. Put your \
             recovery copy of the encryption key in {} (amoeba-admin encryption-key --set -)",
            census.closed.len(),
            key_file.display()
        ));
    }
    Ok(ring)
}

/// Makes the key on a first start, then encrypts what is still in plain text
/// or under an older key. Returns the keys and how many files it changed.
// @lat: [[secrets#Encryption at rest]]
pub fn prepare(state_dir: &Path, key_file: &Path) -> Result<(KeyRing, usize), String> {
    let ring = match check(state_dir, key_file)? {
        Some(ring) => ring,
        None => {
            outlives_the_container(key_file)?;
            write_key_file(key_file, &new_key())?;
            read_key_file(key_file)?.ok_or("the new encryption key is not there")?
        }
    };
    let changed = seal_all(state_dir, &ring)?;
    Ok((ring, changed))
}

/// [`prepare`] for this process, when [`KEY_FILE_ENV`] is set.
pub fn start(state_dir: &Path) -> Result<Option<usize>, String> {
    let Some(file) = key_file() else {
        return Ok(None);
    };
    let (ring, changed) = prepare(state_dir, &file)?;
    let _ = RING.set(ring);
    Ok(Some(changed))
}

/// Writes a key file that is not there yet, owner-only.
pub fn write_key_file(file: &Path, key: &str) -> Result<(), String> {
    use std::io::Write;
    KeyRing::parse(key)?;
    let failed = |e: std::io::Error| format!("cannot write {}: {e}", file.display());
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(file).map_err(failed)?;
    out.write_all(format!("{}\n", key.trim()).as_bytes())
        .and_then(|()| out.sync_all())
        .map_err(failed)
}

/// In a container, a key outside a mount would be lost with the container,
/// and every saved key with it.
fn outlives_the_container(key_file: &Path) -> Result<(), String> {
    #[cfg(unix)]
    if crate::lifecycle::sandbox::gateway_container().is_some() {
        use std::os::unix::fs::MetadataExt;
        let dir = key_file.parent().unwrap_or(Path::new("/"));
        let device = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).ok();
        if device(dir).is_none() || device(dir) == device(Path::new("/")) {
            return Err(format!(
                "{} is not on a volume of the gateway's container, so the encryption key would be \
                 lost when it is recreated; mount one there, as docker-compose.quickstart.yml does",
                dir.display()
            ));
        }
    }
    Ok(())
}

/// Encrypts every file that is not under the current key. The old content is
/// replaced only after the new file was read back and opened.
fn seal_all(state_dir: &Path, ring: &KeyRing) -> Result<usize, String> {
    let current = format!("{PREFIX}{}:", ring.current());
    let mut changed = 0;
    for (path, name) in places(state_dir)? {
        let failed = |e: std::io::Error| format!("cannot encrypt {name}: {e}");
        let Ok(stored) = std::fs::read_to_string(&path) else {
            tracing::warn!("{name} is not text and stays as it is");
            continue;
        };
        if stored.starts_with(&current) {
            continue;
        }
        let value = open_with(Some(ring), &name, &stored)?;
        let tmp = path.with_file_name(format!(
            ".{}.sealing",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
        crate::auth::users::write_private(&tmp, &ring.seal(&name, value.as_bytes()))
            .map_err(failed)?;
        let back = std::fs::read_to_string(&tmp).map_err(failed)?;
        if open_with(Some(ring), &name, &back)? != value {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("{name} did not read back; it stays as it was"));
        }
        std::fs::rename(&tmp, &path).map_err(failed)?;
        changed += 1;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("secrets/stripe")).unwrap();
        std::fs::write(dir.path().join("secrets/stripe/KEY"), "sk_live_1\n").unwrap();
        std::fs::write(dir.path().join(IDP_SESSIONS), r#"{"ana":"rt-1"}"#).unwrap();
        dir
    }

    fn all_text(dir: &Path) -> String {
        let places = places(dir).unwrap();
        places
            .iter()
            .map(|(p, _)| std::fs::read_to_string(p).unwrap())
            .collect()
    }

    // @lat: [[secrets#Encryption at rest#Existing installs]]
    #[test]
    fn plain_keys_are_encrypted_once_and_stay_readable() {
        let dir = state();
        let file = dir.path().join("elsewhere/key");
        let (ring, changed) = prepare(dir.path(), &file).unwrap();
        assert_eq!(changed, 2);
        let on_disk = all_text(dir.path());
        assert!(!on_disk.contains("sk_live_1") && !on_disk.contains("rt-1"));
        let stored = std::fs::read_to_string(dir.path().join("secrets/stripe/KEY")).unwrap();
        let open = |name: &str| open_with(Some(&ring), name, &stored);
        assert_eq!(open("stripe/KEY").unwrap(), "sk_live_1\n");
        // Moved into another app's place, it does not open.
        assert!(open("evil/KEY").unwrap_err().contains("another place"));
        #[cfg(unix)]
        for path in [&file, &dir.path().join("secrets/stripe/KEY")] {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", path.display());
        }
        // The next start changes nothing.
        assert_eq!(prepare(dir.path(), &file).unwrap().1, 0);
        assert_eq!(all_text(dir.path()), on_disk);
    }

    #[test]
    fn a_missing_or_wrong_key_changes_nothing() {
        let dir = state();
        let file = dir.path().join("elsewhere/key");
        prepare(dir.path(), &file).unwrap();
        let recovery = std::fs::read_to_string(&file).unwrap();
        let before = all_text(dir.path());

        std::fs::remove_file(&file).unwrap();
        let err = prepare(dir.path(), &file).unwrap_err();
        assert!(err.contains("recovery copy"), "{err}");
        assert!(!file.exists(), "no new key in the place of the lost one");

        write_key_file(&file, &new_key()).unwrap();
        assert!(prepare(dir.path(), &file).is_err());
        assert!(write_key_file(&file, &new_key()).is_err(), "never replaced");
        assert_eq!(all_text(dir.path()), before);

        std::fs::remove_file(&file).unwrap();
        write_key_file(&file, &recovery).unwrap();
        assert_eq!(prepare(dir.path(), &file).unwrap().1, 0);
    }

    // @lat: [[secrets#Encryption at rest#Replacing the encryption key]]
    #[test]
    fn a_new_first_key_takes_over() {
        let dir = state();
        let file = dir.path().join("elsewhere/key");
        prepare(dir.path(), &file).unwrap();
        let old = std::fs::read_to_string(&file).unwrap();
        let new = new_key();
        std::fs::write(&file, format!("{new}\n{old}")).unwrap();
        assert_eq!(prepare(dir.path(), &file).unwrap().1, 2);
        // The old one is not needed any more.
        std::fs::write(&file, &new).unwrap();
        assert_eq!(prepare(dir.path(), &file).unwrap().1, 0);
    }

    #[test]
    fn without_a_key_plain_text_works_and_encrypted_says_why_not() {
        assert_eq!(seal_with(None, "a/b", "v"), "v");
        assert_eq!(open_with(None, "a/b", "v").unwrap(), "v");
        let ring = KeyRing::parse(&new_key()).unwrap();
        let sealed = ring.seal("a/b", b"v");
        let err = open_with(None, "a/b", &sealed).unwrap_err();
        assert!(err.contains("no encryption key"), "{err}");
        assert!(KeyRing::parse("short").is_err());
        assert!(KeyRing::parse("").is_err());
    }
}
