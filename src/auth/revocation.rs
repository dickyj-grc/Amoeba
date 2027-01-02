//! Token revocation store: a shared set of revoked JWT IDs (`jti`) with
//! optional write-through persistence to a JSON file.
//!
//! Persistence matters because the signing secret usually survives a process
//! restart (it comes from config/env). Without a persisted revocation list, a
//! restart would silently clear revocations and re-accept every revoked-but-
//! unexpired token. `RevocationStore::persistent` reloads the file at startup
//! so revoked tokens stay revoked for the rest of their lifetime.

use super::Claims;
use super::users::{DisableReason, UserStore};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::warn;

/// Shared set of revoked JWT IDs (`jti`), optionally persisted to disk, and
/// the users whose tokens are refused by `sub` ([`UserCutoff`]).
#[derive(Clone, Default)]
pub struct RevocationStore {
    revoked: Arc<RwLock<HashSet<String>>>,
    persist_path: Option<PathBuf>,
    users: Arc<std::sync::RwLock<UserCutoffs>>,
}

/// Why tokens naming a user are refused, from `users.json`
/// ([`super::users::User::disabled`], `tokens_valid_after`). This is
/// kept in memory only: `users.json` is its record, loaded at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserCutoff {
    /// Every token naming the user is refused.
    pub disabled: bool,
    /// An admin disabled the user, also when `users.json` could not be
    /// written and still says otherwise: signing in does not end it.
    pub by_admin: bool,
    /// Tokens without `iat`, or issued at or before this Unix second, are
    /// refused: they may predate the user's last disable, deletion or change
    /// on the server.
    pub valid_after: u64,
}

#[derive(Default)]
struct UserCutoffs {
    by_user: HashMap<String, UserCutoff>,
    /// Set when `users.json` could not be read at startup: who is disabled
    /// is unknown, so every user token is refused (service tokens still work).
    unknown: bool,
    /// Every token issued up to this second is refused, service tokens
    /// included: a lockdown ended them ([`crate::lockdown`]).
    everyone: u64,
}

impl RevocationStore {
    /// Pure in-memory store: revocations are lost on restart. Intended for
    /// tests; production startup uses `persistent`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads previously persisted revocations from `path` (treated as empty
    /// when the file is missing or corrupt) and persists every future revoke
    /// back to it, so revocations survive process restarts.
    pub fn persistent(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let revoked = std::fs::read_to_string(&path)
            .ok()
            .and_then(|content| serde_json::from_str::<HashSet<String>>(&content).ok())
            .unwrap_or_default();
        Self {
            revoked: Arc::new(RwLock::new(revoked)),
            persist_path: Some(path),
            users: Default::default(),
        }
    }

    fn user_cutoffs(&self) -> std::sync::RwLockWriteGuard<'_, UserCutoffs> {
        self.users.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Takes the disabled users and token cutoffs from `users.json`, or,
    /// when it could not be read, refuses every user token until it can.
    pub fn load_user_cutoffs(&self, users: Result<&UserStore, String>) {
        let mut cutoffs = self.user_cutoffs();
        match users {
            Ok(store) => {
                cutoffs.unknown = false;
                cutoffs.by_user = store
                    .users
                    .iter()
                    .filter_map(|(name, u)| {
                        let cutoff = UserCutoff {
                            disabled: u.is_disabled(),
                            by_admin: u
                                .disabled
                                .as_ref()
                                .is_some_and(|d| d.reason == DisableReason::Admin),
                            valid_after: u
                                .tokens_valid_after
                                .max(u.sign_ins_valid_after)
                                .or(u.disabled.as_ref().map(|d| d.at))?,
                        };
                        Some((name.clone(), cutoff))
                    })
                    .collect();
                for (name, &at) in &store.deleted {
                    let cutoff = cutoffs.by_user.entry(name.clone()).or_insert(UserCutoff {
                        disabled: false,
                        by_admin: false,
                        valid_after: at,
                    });
                    cutoff.valid_after = cutoff.valid_after.max(at);
                }
            }
            Err(e) => {
                warn!(
                    "cannot read the users file ({e}); refusing every user token until it is fixed and the gateway restarts"
                );
                cutoffs.unknown = true;
            }
        }
    }

    /// Refuses every token issued up to `valid_after`, whoever holds it.
    pub fn refuse_everything_before(&self, valid_after: u64) {
        self.user_cutoffs().everyone = valid_after;
    }

    /// Records a disable or enable of `user` in memory. The cutoff only
    /// moves forward, so tokens refused once stay refused.
    pub fn set_user_cutoff(&self, user: &str, disabled: bool, valid_after: u64) {
        let mut cutoffs = self.user_cutoffs();
        let entry = cutoffs
            .by_user
            .entry(user.to_string())
            .or_insert(UserCutoff {
                disabled,
                by_admin: false,
                valid_after,
            });
        entry.disabled = disabled;
        entry.by_admin &= disabled;
        entry.valid_after = entry.valid_after.max(valid_after);
    }

    /// Refuses `user`'s tokens issued up to `valid_after` without touching
    /// whether they are disabled, so it cannot undo a disable made meanwhile.
    pub fn raise_user_cutoff(&self, user: &str, valid_after: u64) {
        let mut cutoffs = self.user_cutoffs();
        let entry = cutoffs
            .by_user
            .entry(user.to_string())
            .or_insert(UserCutoff {
                disabled: false,
                by_admin: false,
                valid_after,
            });
        entry.valid_after = entry.valid_after.max(valid_after);
    }

    /// Marks a disable already recorded here as an admin's
    /// ([`UserCutoff::by_admin`]).
    pub fn set_disabled_by_admin(&self, user: &str) {
        if let Some(entry) = self.user_cutoffs().by_user.get_mut(user) {
            entry.by_admin = entry.disabled;
        }
    }

    pub fn user_cutoff(&self, user: &str) -> Option<UserCutoff> {
        self.users
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .by_user
            .get(user)
            .copied()
    }

    /// Refuses a token naming a disabled user, or issued before the user's
    /// tokens were last ended. A token marked `service` names an app, never
    /// a user. The shape of `sub` proves nothing: older accounts may be named
    /// `mcp:<app>` too, so an unmarked token is held to the user of that name.
    pub fn check_user(&self, claims: &Claims) -> Result<(), String> {
        let cutoffs = self.users.read().unwrap_or_else(|e| e.into_inner());
        if cutoffs.everyone > 0 && claims.iat.is_none_or(|iat| iat <= cutoffs.everyone) {
            return Err("a lockdown ended every token from then".to_string());
        }
        if claims.kind.as_deref() == Some("service") {
            return Ok(());
        }
        if cutoffs.unknown {
            // Service tokens from before the mark have no `iat` either; a
            // delegated token's caller already passed this check.
            if claims.sub.starts_with("mcp:") && (claims.iat.is_none() || claims.via.is_some()) {
                return Ok(());
            }
            return Err("user accounts are unavailable".to_string());
        }
        let Some(cutoff) = cutoffs.by_user.get(&claims.sub) else {
            return Ok(());
        };
        if cutoff.disabled {
            return Err("the user is disabled".to_string());
        }
        match claims.iat {
            Some(iat) if iat > cutoff.valid_after => Ok(()),
            _ => Err("the user's tokens from then have ended".to_string()),
        }
    }

    /// Marks a `jti` as revoked.
    pub async fn revoke(&self, jti: String) {
        let inserted = {
            let mut store = self.revoked.write().await;
            store.insert(jti)
        };
        // Only rewrite the file when the set actually changed.
        if inserted {
            self.persist().await;
        }
    }

    /// Returns true if the given `jti` has been revoked.
    pub async fn is_revoked(&self, jti: &str) -> bool {
        let store = self.revoked.read().await;
        store.contains(jti)
    }

    /// Writes the full revoked set to `persist_path` (temp file + rename, so a
    /// crash mid-write can't leave a truncated file), owner-only `0600` since
    /// the set reveals which tokens were force-expired. Best-effort: a failed
    /// write is logged but does not fail the in-memory revoke.
    async fn persist(&self) {
        let Some(path) = &self.persist_path else {
            return;
        };

        let content = {
            let store = self.revoked.read().await;
            match serde_json::to_string_pretty(&*store) {
                Ok(content) => content,
                Err(e) => {
                    warn!("failed to serialize revocation set for {path:?}: {e}");
                    return;
                }
            }
        };

        let tmp = path.with_extension("tmp");
        if let Err(e) = std::fs::write(&tmp, &content) {
            warn!("failed to write revocation file {tmp:?}: {e}");
            return;
        }
        restrict_to_owner(&tmp);
        if let Err(e) = std::fs::rename(&tmp, path) {
            warn!("failed to replace revocation file {path:?}: {e}");
        }
    }
}

#[cfg(unix)]
pub(crate) fn restrict_to_owner(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        warn!("failed to set permissions on {path:?}: {e}");
    }
}

#[cfg(not(unix))]
pub(crate) fn restrict_to_owner(_path: &std::path::Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_revocation_file(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "amoeba-revocation-test-{}-{label}.json",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn revokes_and_checks_a_jti() {
        let store = RevocationStore::new();
        assert!(!store.is_revoked("abc123").await);
        store.revoke("abc123".to_string()).await;
        assert!(store.is_revoked("abc123").await);
    }

    #[tokio::test]
    async fn unknown_jti_is_not_revoked() {
        let store = RevocationStore::new();
        store.revoke("abc123".to_string()).await;
        assert!(!store.is_revoked("other").await);
    }

    #[tokio::test]
    async fn persistent_store_survives_restart() {
        let path = temp_revocation_file("restart");
        let store = RevocationStore::persistent(&path);
        store.revoke("token-1".to_string()).await;

        // A "restart": brand-new store instance over the same file.
        let restarted = RevocationStore::persistent(&path);
        assert!(restarted.is_revoked("token-1").await);
        assert!(!restarted.is_revoked("token-2").await);

        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn missing_persist_file_starts_empty() {
        let path = temp_revocation_file("missing");
        let store = RevocationStore::persistent(&path);
        assert!(!store.is_revoked("anything").await);
        // Revoking creates the file.
        store.revoke("fresh".to_string()).await;
        assert!(path.exists());
        std::fs::remove_file(&path).ok();
    }

    fn token(sub: &str, iat: Option<u64>) -> Claims {
        Claims {
            sub: sub.into(),
            iat,
            ..Default::default()
        }
    }

    // @lat: [[users#Disabling a user#Token age decides after an enable]]
    #[test]
    fn a_cutoff_refuses_tokens_from_its_own_second_and_without_iat() {
        let store = RevocationStore::new();
        store.set_user_cutoff("ana", false, 1_000);
        // Issued in the second of the disable or enable: refused, since it
        // may come from before it.
        assert!(store.check_user(&token("ana", Some(1_000))).is_err());
        assert!(store.check_user(&token("ana", Some(999))).is_err());
        assert!(store.check_user(&token("ana", None)).is_err());
        assert!(store.check_user(&token("ana", Some(1_001))).is_ok());
        // Never moved back, and a disable refuses everything.
        store.set_user_cutoff("ana", false, 10);
        assert!(store.check_user(&token("ana", Some(1_000))).is_err());
        store.set_user_cutoff("ana", true, 10);
        assert!(store.check_user(&token("ana", Some(5_000))).is_err());
        // Other users, legacy tokens included, and service tokens pass.
        assert!(store.check_user(&token("budi", None)).is_ok());
        assert!(store.check_user(&token("mcp:reports", None)).is_ok());
    }

    // @lat: [[users#Disabling a user#Service tokens are told apart by their mark]]
    #[test]
    fn a_service_token_is_known_by_its_mark_not_its_name() {
        let store = RevocationStore::new();
        let service = Claims {
            kind: Some("service".into()),
            ..token("mcp:reports", Some(5))
        };
        let old_service = token("mcp:reports", None);
        let user = token("mcp:reports", Some(5));
        let delegated = Claims {
            via: Some("reports".into()),
            ..user.clone()
        };
        // No user of that name was ever disabled: all pass.
        for t in [&service, &old_service, &user, &delegated] {
            assert!(store.check_user(t).is_ok());
        }
        // Such a user is disabled: only the marked token surely is not theirs.
        store.set_user_cutoff("mcp:reports", true, 1);
        assert!(store.check_user(&service).is_ok());
        for t in [&old_service, &user, &delegated] {
            assert!(store.check_user(t).is_err());
        }
        // Users unknown: service tokens, old ones too, pass; users do not.
        let store = RevocationStore::new();
        store.load_user_cutoffs(Err("corrupt".into()));
        for t in [&service, &old_service, &delegated] {
            assert!(store.check_user(t).is_ok());
        }
        for sub in ["mcp:reports", "si:ti", "budi"] {
            assert!(store.check_user(&token(sub, Some(5))).is_err(), "{sub}");
        }
        assert!(store.check_user(&token("si:ti", None)).is_err());
    }
}
