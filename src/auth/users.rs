//! Local user store for local_jwt mode: username -> password hash, roles, org_id.
//! Backs `/etc/amoeba/users.json` (see `config/users.example.json`).

use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct User {
    /// Empty for a user who signs in with an identity provider: no password
    /// verifies against it.
    pub password_hash: String,
    pub roles: Vec<String>,
    pub org_id: String,
    /// Set for users created by signing in with an identity provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idp: Option<IdpLink>,
    /// Set while the user is disabled. A disabled user cannot sign in or get
    /// tokens, and every token naming them is refused
    /// ([`crate::auth::revocation::RevocationStore`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<Disabled>,
    /// Tokens for this user issued at or before this second are refused,
    /// even after the user is enabled again. Set on every disable and enable,
    /// and by `amoeba-admin` with a new password or roles; without it all
    /// their tokens count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_valid_after: Option<u64>,
    /// Like `tokens_valid_after`, but keeps the user's AI app connections:
    /// set when an admin changes their roles in the console. Each connection
    /// gets the new roles at its next refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_ins_valid_after: Option<u64>,
}

impl User {
    pub fn is_disabled(&self) -> bool {
        self.disabled.is_some()
    }

    /// Refuses every token issued up to `now`, once the gateway reads this.
    pub fn end_tokens(&mut self, now: u64) {
        self.tokens_valid_after = Some(self.tokens_valid_after.unwrap_or(0).max(now));
    }

    /// Refuses every token issued up to `now`, but leaves the refresh tokens
    /// of AI app connections alone ([`Self::sign_ins_valid_after`]).
    pub fn end_sign_ins(&mut self, now: u64) {
        self.sign_ins_valid_after = Some(self.sign_ins_valid_after.unwrap_or(0).max(now));
    }

    /// Disabled because their identity provider refused them: signing in
    /// with it again ends that. An admin's disable is ended only by an admin.
    pub fn may_return_by_sign_in(&self) -> bool {
        self.disabled
            .as_ref()
            .is_some_and(|d| d.reason == DisableReason::IdpRefused)
    }
}

/// When, why and by whom a user was disabled.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Disabled {
    /// Unix seconds.
    pub at: u64,
    pub reason: DisableReason,
    /// The admin; absent when Amoeba did it itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DisableReason {
    Admin,
    /// The identity provider refused the user's refresh token.
    IdpRefused,
}

/// Which identity provider account a user is.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct IdpLink {
    /// `auth.providers` id.
    pub provider: String,
    /// The IdP's stable user id (the mapped subject claim).
    pub subject: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct UserStore {
    pub users: HashMap<String, User>,
    /// Names of deleted users and when (Unix seconds). Their tokens from
    /// before stay refused, also when someone new gets the name.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub deleted: HashMap<String, u64>,
}

#[derive(Debug)]
pub enum UserStoreError {
    AlreadyExists(String),
    NotFound(String),
    Hash(String),
    Io(String),
}

impl fmt::Display for UserStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UserStoreError::AlreadyExists(u) => write!(f, "user '{u}' already exists"),
            UserStoreError::NotFound(u) => write!(f, "user '{u}' not found"),
            UserStoreError::Hash(e) => write!(f, "password hashing failed: {e}"),
            UserStoreError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for UserStoreError {}

/// Hashes a plaintext password using Argon2id with a fresh random salt.
pub fn hash_password(password: &str) -> Result<String, UserStoreError> {
    // argon2 draws a fresh 16-byte salt from the OS RNG.
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|h: PasswordHash| h.to_string())
        .map_err(|e| UserStoreError::Hash(e.to_string()))
}

/// Verifies a plaintext password against a stored Argon2 hash string.
pub fn verify_password(password: &str, password_hash: &str) -> bool {
    let Ok(parsed_hash) = PasswordHash::new(password_hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed_hash)
        .is_ok()
}

/// How long a writer waits for another process to finish with `users.json`.
pub const USERS_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const USERS_LOCK_POLL: Duration = Duration::from_millis(20);

/// The right to change `users.json`, shared by the gateway and `amoeba-admin`. Hold it from
/// `load` to `save`: a writer that loaded before another saved would undo that save. The system
/// releases it when the holder drops it or dies.
///
/// It locks the directory, not the file: every save replaces the file, and a lock file made by a
/// root `amoeba-admin` could not be opened by a gateway running as another user. Reading needs no
/// lock, since a save is a rename. Does nothing on systems other than Unix.
#[derive(Debug)]
#[must_use = "the lock is released when this is dropped"]
pub struct UsersFileLock {
    #[cfg(unix)]
    _dir: std::fs::File,
}

impl UsersFileLock {
    /// Takes the lock if it is free; `None` while someone else holds it.
    #[cfg(unix)]
    pub fn try_acquire(users_file: &str) -> Result<Option<Self>, UserStoreError> {
        let dir = match std::path::Path::new(users_file).parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => std::path::Path::new("."),
        };
        let failed = |e: std::io::Error| {
            UserStoreError::Io(format!("cannot lock {} for a change: {e}", dir.display()))
        };
        // As `save` does: the first user may come before the directory.
        std::fs::create_dir_all(dir).map_err(failed)?;
        let file = std::fs::File::open(dir).map_err(failed)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _dir: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(failed(e)),
        }
    }

    #[cfg(not(unix))]
    pub fn try_acquire(_users_file: &str) -> Result<Option<Self>, UserStoreError> {
        Ok(Some(Self {}))
    }

    /// Waits up to [`USERS_LOCK_TIMEOUT`], blocking the thread: for `amoeba-admin` and startup.
    pub fn acquire(users_file: &str) -> Result<Self, UserStoreError> {
        let deadline = Instant::now() + USERS_LOCK_TIMEOUT;
        loop {
            if let Some(lock) = Self::try_acquire(users_file)? {
                return Ok(lock);
            }
            if Instant::now() >= deadline {
                return Err(Self::timed_out(users_file));
            }
            std::thread::sleep(USERS_LOCK_POLL);
        }
    }

    /// Waits until `deadline` without blocking the thread; tries at least once.
    pub async fn acquire_until(
        users_file: &str,
        deadline: Instant,
    ) -> Result<Self, UserStoreError> {
        loop {
            if let Some(lock) = Self::try_acquire(users_file)? {
                return Ok(lock);
            }
            if Instant::now() >= deadline {
                return Err(Self::timed_out(users_file));
            }
            tokio::time::sleep(USERS_LOCK_POLL).await;
        }
    }

    fn timed_out(users_file: &str) -> UserStoreError {
        UserStoreError::Io(format!(
            "{users_file} is being changed by another process; nothing was written, try again"
        ))
    }
}

impl UserStore {
    /// Loads the store from disk, returning an empty store if the file doesn't exist yet.
    pub fn load(path: &str) -> Result<Self, UserStoreError> {
        match std::fs::read_to_string(path) {
            Ok(content) => {
                serde_json::from_str(&content).map_err(|e| UserStoreError::Io(e.to_string()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(UserStoreError::Io(e.to_string())),
        }
    }

    /// Writes the store to disk as pretty-printed JSON, creating parent directories as needed.
    /// The file is written with `0600` permissions (owner read/write only) since it holds
    /// password hashes. It is written beside the old one and renamed over it, so a write that
    /// fails halfway leaves the last saved users in place.
    pub fn save(&self, path: &str) -> Result<(), UserStoreError> {
        let content =
            serde_json::to_string_pretty(self).map_err(|e| UserStoreError::Io(e.to_string()))?;
        if let Some(parent) = std::path::Path::new(path).parent() {
            std::fs::create_dir_all(parent).map_err(|e| UserStoreError::Io(e.to_string()))?;
        }
        // Named per process: `amoeba-admin` may save while the gateway does.
        let tmp = format!("{path}.{}.tmp", std::process::id());
        write_private(&tmp, &content)
            .map_err(|e| UserStoreError::Io(e.to_string()))
            .and_then(|()| keep_owner(path, &tmp))
            .and_then(|()| {
                std::fs::rename(&tmp, path).map_err(|e| UserStoreError::Io(e.to_string()))
            })
            .inspect_err(|_| {
                let _ = std::fs::remove_file(&tmp);
            })
    }

    /// Drops every end of tokens that is not part of a disable.
    pub fn forget_ended_tokens(&mut self) {
        self.deleted.clear();
        for user in self.users.values_mut().filter(|u| !u.is_disabled()) {
            user.tokens_valid_after = None;
            user.sign_ins_valid_after = None;
        }
    }

    /// Registers a new user with a freshly hashed password. Fails if the username is taken.
    pub fn add_user(
        &mut self,
        username: &str,
        password: &str,
        roles: Vec<String>,
        org_id: String,
    ) -> Result<(), UserStoreError> {
        if self.users.contains_key(username) {
            return Err(UserStoreError::AlreadyExists(username.to_string()));
        }
        let password_hash = hash_password(password)?;
        self.users.insert(
            username.to_string(),
            User {
                password_hash,
                roles,
                org_id,
                idp: None,
                disabled: None,
                tokens_valid_after: None,
                sign_ins_valid_after: None,
            },
        );
        Ok(())
    }

    /// The user linked to an IdP account, if any.
    pub fn find_linked(&self, provider: &str, subject: &str) -> Option<(&String, &User)> {
        self.users.iter().find(|(_, u)| {
            u.idp
                .as_ref()
                .is_some_and(|l| l.provider == provider && l.subject == subject)
        })
    }

    /// Removes a user and ends their tokens ([`Self::deleted`]). Fails if the
    /// username doesn't exist.
    pub fn delete_user(&mut self, username: &str) -> Result<(), UserStoreError> {
        let ended = self
            .tokens_valid_after(username)
            .unwrap_or(0)
            .max(super::issued::now_secs());
        self.users
            .remove(username)
            .ok_or_else(|| UserStoreError::NotFound(username.to_string()))?;
        self.deleted.insert(username.to_string(), ended);
        Ok(())
    }

    /// Tokens naming `username` issued at or before this second are refused:
    /// they belong to a deleted user of that name, or were ended since.
    pub fn tokens_valid_after(&self, username: &str) -> Option<u64> {
        let user = self.users.get(username);
        user.and_then(|u| u.tokens_valid_after)
            .max(self.deleted.get(username).copied())
    }

    /// Updates an existing user's password, roles, and/or org_id. Fields left as
    /// `None` are left unchanged. Fails if the username doesn't exist.
    pub fn update_user(
        &mut self,
        username: &str,
        new_password: Option<&str>,
        new_roles: Option<Vec<String>>,
        new_org_id: Option<String>,
    ) -> Result<(), UserStoreError> {
        let user = self
            .users
            .get_mut(username)
            .ok_or_else(|| UserStoreError::NotFound(username.to_string()))?;

        if let Some(password) = new_password {
            user.password_hash = hash_password(password)?;
        }
        if let Some(roles) = new_roles {
            user.roles = roles;
        }
        if let Some(org_id) = new_org_id {
            user.org_id = org_id;
        }
        Ok(())
    }
}

/// Writes a new file only its owner can read, from the moment it exists. One left there by a
/// save that was killed is replaced, not reused: someone may hold it open.
pub(crate) fn write_private(
    path: impl AsRef<std::path::Path>,
    content: &str,
) -> std::io::Result<()> {
    use std::io::Write;
    let path = path.as_ref();
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e);
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(content.as_bytes())
}

/// Gives `tmp` the owner and group of `path`, if that exists: after `amoeba-admin` ran as root,
/// a gateway running as another user must still be able to read its users.
#[cfg(unix)]
fn keep_owner(path: &str, tmp: &str) -> Result<(), UserStoreError> {
    use std::os::unix::fs::MetadataExt;
    let owner = |p: &str| std::fs::metadata(p).map(|m| (m.uid(), m.gid()));
    let io = |e: std::io::Error| UserStoreError::Io(e.to_string());
    let (uid, gid) = match owner(path) {
        Ok(old) => old,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io(e)),
    };
    if (uid, gid) == owner(tmp).map_err(io)? {
        return Ok(());
    }
    std::os::unix::fs::chown(tmp, Some(uid), Some(gid)).map_err(io)
}

#[cfg(not(unix))]
fn keep_owner(_path: &str, _tmp: &str) -> Result<(), UserStoreError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_and_verifies_a_password() {
        let hash = hash_password("hunter2").unwrap();
        assert!(verify_password("hunter2", &hash));
        assert!(!verify_password("wrong-password", &hash));
    }

    #[test]
    fn verifies_a_hash_made_by_argon2_0_5() {
        // Stored by an earlier release (argon2 0.5.3, default Argon2id parameters):
        // users.json files written before the 0.6 upgrade must keep working.
        let hash = "$argon2id$v=19$m=19456,t=2,p=1$L+2RTMfXrH4/bUxcsoIslg$SxFXhT79v625D+nrOFs7D1mmoLay7h61XK+wsg3Zo3I";
        assert!(verify_password("correct horse battery staple", hash));
        assert!(!verify_password("correct horse battery stapler", hash));
    }

    #[test]
    fn new_hashes_keep_the_default_argon2id_parameters() {
        let hash = hash_password("hunter2").unwrap();
        assert!(
            hash.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"),
            "{hash}"
        );
    }

    #[test]
    fn each_hash_uses_a_unique_salt() {
        let a = hash_password("same-password").unwrap();
        let b = hash_password("same-password").unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn adds_a_new_user() {
        let mut store = UserStore::default();
        store
            .add_user("dicky", "hunter2", vec!["admin".into()], "org_hq".into())
            .unwrap();

        let user = store.users.get("dicky").unwrap();
        assert_eq!(user.roles, vec!["admin".to_string()]);
        assert_eq!(user.org_id, "org_hq");
        assert!(verify_password("hunter2", &user.password_hash));
    }

    #[test]
    fn rejects_adding_a_duplicate_username() {
        let mut store = UserStore::default();
        store
            .add_user("dicky", "hunter2", vec!["admin".into()], "org_hq".into())
            .unwrap();

        let err = store
            .add_user("dicky", "different", vec!["viewer".into()], "org_hq".into())
            .unwrap_err();

        assert!(matches!(err, UserStoreError::AlreadyExists(u) if u == "dicky"));
    }

    #[test]
    fn deletes_an_existing_user() {
        let mut store = UserStore::default();
        store
            .add_user("dicky", "hunter2", vec!["admin".into()], "org_hq".into())
            .unwrap();

        store.delete_user("dicky").unwrap();
        assert!(!store.users.contains_key("dicky"));
    }

    #[test]
    fn rejects_deleting_an_unknown_user() {
        let mut store = UserStore::default();
        let err = store.delete_user("ghost").unwrap_err();
        assert!(matches!(err, UserStoreError::NotFound(u) if u == "ghost"));
    }

    #[test]
    fn updates_password_roles_and_org_independently() {
        let mut store = UserStore::default();
        store
            .add_user("dicky", "hunter2", vec!["viewer".into()], "org_hq".into())
            .unwrap();
        let old_hash = store.users.get("dicky").unwrap().password_hash.clone();

        store
            .update_user("dicky", None, Some(vec!["admin".into()]), None)
            .unwrap();
        let user = store.users.get("dicky").unwrap();
        assert_eq!(user.roles, vec!["admin".to_string()]);
        assert_eq!(user.password_hash, old_hash);
        assert_eq!(user.org_id, "org_hq");

        store
            .update_user("dicky", Some("new-password"), None, Some("org_new".into()))
            .unwrap();
        let user = store.users.get("dicky").unwrap();
        assert_ne!(user.password_hash, old_hash);
        assert!(verify_password("new-password", &user.password_hash));
        assert_eq!(user.org_id, "org_new");
        assert_eq!(user.roles, vec!["admin".to_string()]);
    }

    #[test]
    fn rejects_updating_an_unknown_user() {
        let mut store = UserStore::default();
        let err = store
            .update_user("ghost", Some("pw"), None, None)
            .unwrap_err();
        assert!(matches!(err, UserStoreError::NotFound(u) if u == "ghost"));
    }

    #[test]
    fn load_returns_empty_store_when_file_missing() {
        let store = UserStore::load("/nonexistent/path/users.json").unwrap();
        assert!(store.users.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn save_restricts_file_permissions_to_owner() {
        use std::os::unix::fs::PermissionsExt;

        let path = std::env::temp_dir().join(format!(
            "amoeba-users-test-{}-{}.json",
            std::process::id(),
            "save_restricts_file_permissions_to_owner"
        ));
        let path_str = path.to_str().unwrap();

        let mut store = UserStore::default();
        store
            .add_user("dicky", "hunter2", vec!["admin".into()], "org_hq".into())
            .unwrap();
        store.save(path_str).unwrap();

        let mode = std::fs::metadata(path_str).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        std::fs::remove_file(path_str).unwrap();
    }
}
