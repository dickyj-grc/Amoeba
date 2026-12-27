//! `amoeba-admin backup` / `restore`: the whole state directory
//! (`/etc/amoeba`: config, users, catalog, approved tools, OAuth clients and
//! grants, secrets, certificates) as one zip, encrypted with age.

use age::secrecy::SecretString;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use zip::write::SimpleFileOptions;

/// First entry of every backup; restore refuses an archive without it.
pub const MARKER: &str = "AMOEBA_BACKUP";

/// Who can open a backup.
pub enum Key {
    /// Anyone with the passphrase (scrypt).
    Passphrase(String),
    /// The holder of this age identity (`age1…` public key to encrypt).
    // Classic X25519 keys are what `age-keygen` gives today; keep them working.
    #[allow(deprecated)]
    Recipient(age::x25519::Recipient),
}

/// What opens a backup.
pub enum Unlock {
    Passphrase(String),
    Identity(age::x25519::Identity),
}

/// Zips `dir` (skipping `exclude`, e.g. the output file itself) and
/// encrypts it for `key`. Returns the encrypted bytes and the file count.
// @lat: [[ops#Backup and restore]]
/// The top-level folder left out of every backup: apps' data folders with
/// `backup: false`.
pub const CACHE_DIR: &str = "cache";

pub fn create(dir: &Path, exclude: Option<&Path>, key: Key) -> Result<(Vec<u8>, usize), String> {
    if !dir.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    let exclude = exclude.and_then(|p| p.canonicalize().ok());
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let deflate = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    zip.start_file(MARKER, deflate.unix_permissions(0o600))
        .map_err(|e| e.to_string())?;
    zip.write_all(
        format!(
            "amoeba {}\ncreated {}\n",
            env!("CARGO_PKG_VERSION"),
            crate::lifecycle::container::now_unix()
        )
        .as_bytes(),
    )
    .map_err(|e| e.to_string())?;

    let mut count = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let mut entries: Vec<_> = std::fs::read_dir(&current)
            .map_err(|e| format!("cannot read {}: {e}", current.display()))?
            .filter_map(Result::ok)
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            if exclude
                .as_ref()
                .is_some_and(|x| path.canonicalize().ok().as_ref() == Some(x))
            {
                continue;
            }
            // Apps' data folders marked `backup: false` (models, package
            // caches) live here and can be downloaded again.
            if current == dir && entry.file_name() == CACHE_DIR {
                continue;
            }
            let rel = path
                .strip_prefix(dir)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            if meta.is_dir() {
                zip.add_directory(&rel, deflate.unix_permissions(mode_of(&meta, 0o700)))
                    .map_err(|e| e.to_string())?;
                stack.push(path);
            } else if meta.is_file() {
                let bytes = std::fs::read(&path)
                    .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
                zip.start_file(&rel, deflate.unix_permissions(mode_of(&meta, 0o600)))
                    .map_err(|e| e.to_string())?;
                zip.write_all(&bytes).map_err(|e| e.to_string())?;
                count += 1;
            }
            // Sockets, symlinks and the like are not state; skip them.
        }
    }
    let plain = zip.finish().map_err(|e| e.to_string())?.into_inner();

    let encryptor = match key {
        Key::Passphrase(p) => age::Encryptor::with_user_passphrase(SecretString::from(p)),
        Key::Recipient(r) => {
            age::Encryptor::with_recipients(std::iter::once(&r as &dyn age::Recipient))
                .map_err(|e| e.to_string())?
        }
    };
    let mut out = Vec::new();
    let mut writer = encryptor.wrap_output(&mut out).map_err(|e| e.to_string())?;
    writer.write_all(&plain).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())?;
    Ok((out, count))
}

#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata, _default: u32) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn mode_of(_meta: &std::fs::Metadata, default: u32) -> u32 {
    default
}

/// Decrypts a backup and writes its files under `dir`, keeping their
/// permissions. Refuses a non-empty `dir` unless `overwrite`, and any entry
/// whose path would leave `dir`. Returns the restored file count.
// @lat: [[ops#Backup and restore]]
pub fn restore(
    encrypted: &[u8],
    unlock: Unlock,
    dir: &Path,
    overwrite: bool,
) -> Result<usize, String> {
    let plain = decrypt(encrypted, unlock)?;
    let mut archive =
        zip::ZipArchive::new(Cursor::new(plain)).map_err(|e| format!("not a backup: {e}"))?;
    if archive.by_name(MARKER).is_err() {
        return Err("not an Amoeba backup (no AMOEBA_BACKUP entry)".to_string());
    }
    let non_empty = std::fs::read_dir(dir)
        .map(|mut d| d.next().is_some())
        .unwrap_or(false);
    if non_empty && !overwrite {
        return Err(format!(
            "{} is not empty; stop the gateway and pass --force to replace its files",
            dir.display()
        ));
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;

    let mut count = 0;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let name = entry.name().map(|n| n.into_owned()).unwrap_or_default();
        if name == MARKER {
            continue;
        }
        let Some(rel) = entry.enclosed_name() else {
            return Err(format!("refusing unsafe path in backup: {name}"));
        };
        let target: PathBuf = dir.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
            set_mode(&target, entry.unix_mode());
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        std::fs::write(&target, &bytes)
            .map_err(|e| format!("cannot write {}: {e}", target.display()))?;
        set_mode(&target, entry.unix_mode());
        count += 1;
    }
    Ok(count)
}

fn decrypt(encrypted: &[u8], unlock: Unlock) -> Result<Vec<u8>, String> {
    let decryptor = age::Decryptor::new(encrypted).map_err(|e| format!("not a backup: {e}"))?;
    let mut reader = match (decryptor.is_scrypt(), unlock) {
        (true, Unlock::Passphrase(p)) => {
            // Default max work factor, as `decrypt(passphrase, None)` had before age 0.11.
            let id = age::scrypt::Identity::new(SecretString::from(p));
            decryptor.decrypt(std::iter::once(&id as &dyn age::Identity))
        }
        (false, Unlock::Identity(id)) => {
            decryptor.decrypt(std::iter::once(&id as &dyn age::Identity))
        }
        (true, Unlock::Identity(_)) => {
            return Err("this backup is locked with a passphrase, not a key".to_string());
        }
        (false, Unlock::Passphrase(_)) => {
            return Err("this backup is locked with an age key; pass --identity".to_string());
        }
    }
    .map_err(|e| format!("cannot decrypt: {e}"))?;
    let mut plain = Vec::new();
    reader
        .read_to_end(&mut plain)
        .map_err(|e| format!("cannot decrypt: {e}"))?;
    Ok(plain)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: Option<u32>) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(mode) = mode {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o777));
    }
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: Option<u32>) {}

#[cfg(test)]
#[allow(deprecated)] // the tests use classic X25519 keys, as operators do
mod tests {

    // Files written by age 0.10.1, the version Amoeba 0.2.2 shipped with: backups made
    // before the age 0.13 upgrade must still open. Test-only key, made for this fixture.
    const AGE_0_10_PASSPHRASE: &str = "YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IHNjcnlwdCBEZ1hoWitPUGhMMk9oYzFwL1lycFlBIDE0CnIrekltMVVGZncvQnZjRWZmUUxyUnN2RzREWGQ5WFdhQzFHelVzVHdFdG8KLS0tIGtsZEh4dlduT1NJSkF0ci9PckZLWlRzMTFRMmxiMmx6RTNiSHpEYThlaGsKGDnrQ2X/zHpJLCjy5Dd0J0+blJ6aEVZ2qh3NdF3xUKzbiWvbsM8h+7gdFWBh7AZi6og=";
    const AGE_0_10_RECIPIENT: &str = "YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IFgyNTUxOSAwZkxOR1U4U2VxRlFnVEphSUdyZExYdjJWTUJRUXllb1dweVZpSFFBclVzCkZNa2JpT25NVU9MRldhRitxVC9UUzdiOEpRUDFiQXZpbXZ1QUlsUmZ2eUUKLT4gMy1ncmVhc2UgS3koIz4oJCBJM257dSBGVSA+WAowVUsraWtidzlJZkRpZnM1YmdBQi9VOUpuRlZTV2dVcUpDMXVETEFHYkhUQzB6T0FKMW5WUzdpWGJrOUNIZXZSCktxZDVpQ2FwaVhGUGlmdjNXWDNGS3BzOFZlbDNtMkE4dkY2RHArYStZUmZQN2RwYnhPZHFOMVpXWmFnCi0tLSBqYTg5WnNuUHN3dzFhdkMxR25OcURaZUpob0lwbTN6aHkyL2xDZlBwSHlZCvU2JsotZlgN+/EvlAj7XqNnNoi4fLaZUUNZYGDe3zG1qfBbCN2A+N8f+baTt+g53Lp3";
    const AGE_0_10_IDENTITY: &str =
        "AGE-SECRET-KEY-1UNNP5CJNUE3VU4UK2393658WHZVN5RD6KJ7XVPJFDRM6NKE7PP2S3ZHH3Y";

    fn fixture(b64: &str) -> Vec<u8> {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap()
    }

    #[test]
    fn opens_a_passphrase_file_made_by_age_0_10() {
        let plain = decrypt(
            &fixture(AGE_0_10_PASSPHRASE),
            Unlock::Passphrase("correct horse battery staple".into()),
        )
        .unwrap();
        assert_eq!(plain, b"made by age 0.10.1");
        assert!(
            decrypt(
                &fixture(AGE_0_10_PASSPHRASE),
                Unlock::Passphrase("wrong".into())
            )
            .is_err()
        );
    }

    #[test]
    fn opens_a_key_file_made_by_age_0_10() {
        let id = AGE_0_10_IDENTITY.parse::<age::x25519::Identity>().unwrap();
        let plain = decrypt(&fixture(AGE_0_10_RECIPIENT), Unlock::Identity(id)).unwrap();
        assert_eq!(plain, b"made by age 0.10.1");
    }

    #[test]
    fn says_which_kind_of_key_a_backup_needs() {
        let id = AGE_0_10_IDENTITY.parse::<age::x25519::Identity>().unwrap();
        let err = decrypt(&fixture(AGE_0_10_PASSPHRASE), Unlock::Identity(id)).unwrap_err();
        assert!(err.contains("passphrase"), "{err}");
        let err = decrypt(
            &fixture(AGE_0_10_RECIPIENT),
            Unlock::Passphrase("correct horse battery staple".into()),
        )
        .unwrap_err();
        assert!(err.contains("--identity"), "{err}");
    }
    use super::*;
    use age::secrecy::ExposeSecret;

    fn state_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("users.json"), r#"{"admin":{}}"#).unwrap();
        std::fs::write(dir.path().join("services.json"), r#"{"services":{}}"#).unwrap();
        std::fs::create_dir_all(dir.path().join("acme")).unwrap();
        std::fs::write(dir.path().join("acme/cached_cert_x"), "PEM").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                dir.path().join("users.json"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        dir
    }

    // @lat: [[ops#Backup and restore#Round trip]]
    #[test]
    fn a_backup_restores_every_file_with_its_permissions() {
        let src = state_dir();
        let (bytes, count) = create(src.path(), None, Key::Passphrase("pw-123456".into())).unwrap();
        assert_eq!(count, 3);

        let dst = tempfile::tempdir().unwrap();
        let restored = restore(
            &bytes,
            Unlock::Passphrase("pw-123456".into()),
            dst.path(),
            false,
        )
        .unwrap();
        assert_eq!(restored, 3);
        assert_eq!(
            std::fs::read_to_string(dst.path().join("users.json")).unwrap(),
            r#"{"admin":{}}"#
        );
        assert_eq!(
            std::fs::read_to_string(dst.path().join("acme/cached_cert_x")).unwrap(),
            "PEM"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dst.path().join("users.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    // @lat: [[ops#Backup and restore#Unreadable without the key]]
    #[test]
    fn app_caches_are_left_out() {
        let src = state_dir();
        std::fs::create_dir_all(src.path().join("cache/ollama/models")).unwrap();
        std::fs::write(src.path().join("cache/ollama/models/big"), "x").unwrap();
        std::fs::create_dir_all(src.path().join("data/fs/files")).unwrap();
        std::fs::write(src.path().join("data/fs/files/note"), "keep").unwrap();
        let (bytes, _) = create(src.path(), None, Key::Passphrase("pw-123456".into())).unwrap();
        let dst = tempfile::tempdir().unwrap();
        restore(
            &bytes,
            Unlock::Passphrase("pw-123456".into()),
            dst.path(),
            true,
        )
        .unwrap();
        assert!(!dst.path().join("cache").exists());
        assert_eq!(
            std::fs::read_to_string(dst.path().join("data/fs/files/note")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn a_backup_cannot_be_read_without_the_key() {
        let src = state_dir();
        let (bytes, _) = create(src.path(), None, Key::Passphrase("right".into())).unwrap();
        assert!(
            !bytes.windows(b"admin".len()).any(|w| w == b"admin"),
            "plaintext leaked"
        );
        let dst = tempfile::tempdir().unwrap();
        assert!(
            restore(
                &bytes,
                Unlock::Passphrase("wrong".into()),
                dst.path(),
                false
            )
            .is_err()
        );

        let identity = age::x25519::Identity::generate();
        let (bytes, _) = create(src.path(), None, Key::Recipient(identity.to_public())).unwrap();
        let other = age::x25519::Identity::generate();
        assert!(restore(&bytes, Unlock::Identity(other), dst.path(), false).is_err());
        let key = identity.to_string();
        let same = key
            .expose_secret()
            .parse::<age::x25519::Identity>()
            .unwrap();
        assert_eq!(
            restore(&bytes, Unlock::Identity(same), dst.path(), false).unwrap(),
            3
        );
    }

    #[test]
    fn restore_will_not_overwrite_a_live_directory_by_accident() {
        let src = state_dir();
        let (bytes, _) = create(src.path(), None, Key::Passphrase("pw".into())).unwrap();
        let busy = state_dir();
        let err = restore(&bytes, Unlock::Passphrase("pw".into()), busy.path(), false).unwrap_err();
        assert!(err.contains("--force"), "{err}");
        assert!(restore(&bytes, Unlock::Passphrase("pw".into()), busy.path(), true).is_ok());
    }

    #[test]
    fn the_output_file_is_left_out_of_its_own_backup() {
        let src = state_dir();
        let out = src.path().join("backup.age");
        std::fs::write(&out, "old").unwrap();
        let (_, count) = create(src.path(), Some(&out), Key::Passphrase("pw".into())).unwrap();
        assert_eq!(count, 3);
    }
}
