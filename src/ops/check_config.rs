//! `amoeba --check-config`: everything the gateway reads at startup, checked
//! without starting it or writing anything. `amoeba-admin upgrade` runs the
//! new version with this flag against the current state before switching.

use crate::auth::users::UserStore;
use crate::config::settings::{AUTH_MODE_LOCAL_JWT, AmoebaConfig};
use crate::config::watcher::load_catalog;
use std::path::Path;

/// Checks what a loaded config points at: the signing secret (local JWT
/// mode), the users file and the service catalog. Files that do not exist
/// yet pass, since the first start creates them. Returns one line per check.
// @lat: [[ops#Upgrade#Gateway check flag]]
pub fn check_loaded(config: &AmoebaConfig, services_file: &str) -> Result<Vec<String>, String> {
    let mut lines = vec![format!("auth mode {}", config.auth.mode)];
    if config.auth.mode == AUTH_MODE_LOCAL_JWT {
        let secret = config.auth.resolve_jwt_secret()?;
        if secret.is_empty() {
            return Err("auth.jwt_secret is empty".into());
        }
        lines.push("signing secret resolves".into());
    }
    let users = &config.auth.users_file;
    if Path::new(users).is_file() {
        let store = UserStore::load(users).map_err(|e| format!("{users}: {e}"))?;
        lines.push(format!("{users}: {} user(s)", store.users.len()));
    } else {
        lines.push(format!("{users}: not there yet"));
    }
    if Path::new(services_file).is_file() {
        let catalog = load_catalog(services_file).map_err(|e| format!("{services_file}: {e}"))?;
        lines.push(format!(
            "{services_file}: {} app(s)",
            catalog.services.len()
        ));
    } else {
        lines.push(format!("{services_file}: not there yet"));
    }
    if let Some(key_file) = crate::sealed::key_file() {
        let state_dir = crate::state::config_dir_of(services_file);
        lines.push(match crate::sealed::check(&state_dir, &key_file)? {
            Some(ring) => format!("encryption key {} opens the saved keys", ring.current()),
            None => "encryption key: made on the first start".into(),
        });
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(dir: &Path, secret: &str) -> AmoebaConfig {
        let users = dir.join("users.json");
        toml::from_str(&format!(
            "[auth]\nmode = \"local_jwt\"\njwt_secret = \"{secret}\"\nusers_file = \"{}\"\n",
            users.display()
        ))
        .unwrap()
    }

    #[test]
    fn missing_files_pass_and_broken_ones_fail() {
        let dir = tempfile::tempdir().unwrap();
        let services = dir.path().join("services.json");
        let services = services.to_str().unwrap();
        let c = config(dir.path(), "0123456789abcdef0123456789abcdef");
        assert!(check_loaded(&c, services).is_ok());

        std::fs::write(services, "{ not json").unwrap();
        let err = check_loaded(&c, services).unwrap_err();
        assert!(err.contains("services.json"), "{err}");

        std::fs::remove_file(services).unwrap();
        std::fs::write(dir.path().join("users.json"), "[[[").unwrap();
        assert!(check_loaded(&c, services).is_err());
    }

    #[test]
    fn unresolved_secret_fails() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(dir.path(), "env:AMOEBA_TEST_SECRET_THAT_IS_NEVER_SET");
        let err = check_loaded(&c, "/nonexistent/services.json").unwrap_err();
        assert!(
            err.contains("AMOEBA_TEST_SECRET_THAT_IS_NEVER_SET"),
            "{err}"
        );
    }
}
