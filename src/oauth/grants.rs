//! Connected AI apps: one grant per approved sign-in (a refresh-token
//! "family"), persisted next to the catalog as `oauth_grants.json`.
//!
//! Only a SHA-256 hash of each refresh token is stored. A refresh token is
//! rotated on every use; presenting one that was already used means it was
//! copied, so the whole grant is revoked, together with the access tokens it
//! issued ([`RotateError::Reused`]).

use super::pkce::{random_token, s256};
use crate::auth::issued::now_secs;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Mutex;
use tracing::warn;

/// How many used token hashes a grant remembers for reuse detection.
const USED_HASHES_KEPT: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Grant {
    pub id: String,
    pub user: String,
    pub client_id: String,
    #[serde(default)]
    pub client_name: Option<String>,
    pub resource: String,
    pub scope: String,
    /// Unix seconds.
    pub created_at: u64,
    pub last_used_at: u64,
    /// The current refresh token expires then; each rotation extends it.
    pub expires_at: u64,
    current_hash: String,
    #[serde(default)]
    used_hashes: Vec<String>,
    /// Access tokens issued under this grant: `(jti, exp)`.
    #[serde(default)]
    access_tokens: Vec<(String, u64)>,
}

impl Grant {
    /// Access token ids that have not expired yet, to revoke with the grant.
    pub fn live_access_tokens(&self) -> Vec<String> {
        let now = now_secs();
        self.access_tokens
            .iter()
            .filter(|(_, exp)| *exp > now)
            .map(|(jti, _)| jti.clone())
            .collect()
    }
}

/// What the console shows for a grant.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GrantView {
    pub id: String,
    pub user: String,
    pub client_id: String,
    pub client_name: Option<String>,
    pub resource: String,
    pub scope: String,
    pub created_at: u64,
    pub last_used_at: u64,
    pub expires_at: u64,
}

impl From<&Grant> for GrantView {
    fn from(g: &Grant) -> Self {
        Self {
            id: g.id.clone(),
            user: g.user.clone(),
            client_id: g.client_id.clone(),
            client_name: g.client_name.clone(),
            resource: g.resource.clone(),
            scope: g.scope.clone(),
            created_at: g.created_at,
            last_used_at: g.last_used_at,
            expires_at: g.expires_at,
        }
    }
}

pub struct NewGrant<'a> {
    pub user: &'a str,
    pub client_id: &'a str,
    pub client_name: Option<&'a str>,
    pub resource: &'a str,
    pub scope: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RotateError {
    /// Unknown, expired, or for another client.
    Invalid,
    /// A refresh token that was already used: the grant is gone and these
    /// access tokens must be revoked.
    Reused(Box<Grant>),
}

#[derive(Default)]
pub struct GrantStore {
    grants: Mutex<Vec<Grant>>,
    persist_path: Option<PathBuf>,
}

impl GrantStore {
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Loads `path` (empty when missing or corrupt) and writes every change back.
    pub fn persistent(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let grants = std::fs::read_to_string(&path)
            .ok()
            .and_then(|c| serde_json::from_str::<Vec<Grant>>(&c).ok())
            .unwrap_or_default();
        Self {
            grants: Mutex::new(grants),
            persist_path: Some(path),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Grant>> {
        self.grants.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts a grant and returns its first refresh token and the grant id.
    pub fn start(&self, new: NewGrant<'_>, ttl_secs: u64) -> (String, String) {
        let token = random_token(32);
        let now = now_secs();
        let id = uuid::Uuid::new_v4().to_string();
        {
            let mut grants = self.lock();
            grants.retain(|g| g.expires_at > now);
            grants.push(Grant {
                id: id.clone(),
                user: new.user.to_string(),
                client_id: new.client_id.to_string(),
                client_name: new.client_name.map(String::from),
                resource: new.resource.to_string(),
                scope: new.scope.to_string(),
                created_at: now,
                last_used_at: now,
                expires_at: now + ttl_secs,
                current_hash: s256(&token),
                used_hashes: Vec::new(),
                access_tokens: Vec::new(),
            });
        }
        self.persist();
        (token, id)
    }

    /// The live grant a refresh token belongs to, without using it up, so
    /// checks that may fail for a while (the user's IdP is down) leave the
    /// token valid.
    pub fn peek(&self, token: &str, client_id: &str) -> Option<Grant> {
        let hash = s256(token);
        let now = now_secs();
        self.lock()
            .iter()
            .find(|g| g.current_hash == hash && g.client_id == client_id && g.expires_at > now)
            .cloned()
    }

    /// A grant for access tokens from ID-JAG assertions: no refresh token,
    /// one per user, client and resource, listed (and revocable) among the
    /// connected apps while its tokens last.
    pub fn assertion_grant(&self, new: NewGrant<'_>, until: u64) -> String {
        let now = now_secs();
        let id = {
            let mut grants = self.lock();
            grants.retain(|g| g.expires_at > now);
            if let Some(g) = grants.iter_mut().find(|g| {
                g.current_hash.is_empty()
                    && g.user == new.user
                    && g.client_id == new.client_id
                    && g.resource == new.resource
            }) {
                g.last_used_at = now;
                g.expires_at = g.expires_at.max(until);
                g.id.clone()
            } else {
                let id = uuid::Uuid::new_v4().to_string();
                grants.push(Grant {
                    id: id.clone(),
                    user: new.user.to_string(),
                    client_id: new.client_id.to_string(),
                    client_name: new.client_name.map(String::from),
                    resource: new.resource.to_string(),
                    scope: new.scope.to_string(),
                    created_at: now,
                    last_used_at: now,
                    expires_at: until,
                    // No refresh token can match an empty hash.
                    current_hash: String::new(),
                    used_hashes: Vec::new(),
                    access_tokens: Vec::new(),
                });
                id
            }
        };
        self.persist();
        id
    }

    /// Swaps a refresh token for a new one in the same grant.
    pub fn rotate(
        &self,
        token: &str,
        client_id: &str,
        ttl_secs: u64,
    ) -> Result<(String, Grant), RotateError> {
        let hash = s256(token);
        let now = now_secs();
        let result = {
            let mut grants = self.lock();
            if let Some(pos) = grants.iter().position(|g| g.used_hashes.contains(&hash)) {
                Err(RotateError::Reused(Box::new(grants.remove(pos))))
            } else if let Some(grant) = grants.iter_mut().find(|g| g.current_hash == hash) {
                if grant.client_id != client_id || grant.expires_at <= now {
                    return Err(RotateError::Invalid);
                }
                let next = random_token(32);
                let old = std::mem::replace(&mut grant.current_hash, s256(&next));
                grant.used_hashes.push(old);
                if grant.used_hashes.len() > USED_HASHES_KEPT {
                    grant.used_hashes.remove(0);
                }
                grant.last_used_at = now;
                grant.expires_at = now + ttl_secs;
                Ok((next, grant.clone()))
            } else {
                return Err(RotateError::Invalid);
            }
        };
        self.persist();
        result
    }

    /// Notes an access token issued under `grant_id`, so revoking the grant
    /// revokes it too.
    pub fn record_access_token(&self, grant_id: &str, jti: &str, exp: u64) {
        {
            let now = now_secs();
            let mut grants = self.lock();
            let Some(grant) = grants.iter_mut().find(|g| g.id == grant_id) else {
                return;
            };
            grant.access_tokens.retain(|(_, e)| *e > now);
            grant.access_tokens.push((jti.to_string(), exp));
        }
        self.persist();
    }

    /// Unexpired grants, optionally for one user, newest first.
    pub fn list(&self, user: Option<&str>) -> Vec<GrantView> {
        let now = now_secs();
        let mut out: Vec<GrantView> = self
            .lock()
            .iter()
            .filter(|g| g.expires_at > now && user.is_none_or(|u| g.user == u))
            .map(GrantView::from)
            .collect();
        out.sort_by_key(|g| std::cmp::Reverse(g.created_at));
        out
    }

    pub fn revoke(&self, id: &str) -> Option<Grant> {
        let removed = {
            let mut grants = self.lock();
            let pos = grants.iter().position(|g| g.id == id)?;
            grants.remove(pos)
        };
        self.persist();
        Some(removed)
    }

    /// Takes the unexpired access tokens of all of `user`'s grants, keeping
    /// the grants, so a refresh issues new tokens (with current roles).
    pub fn take_access_tokens_of_user(&self, user: &str) -> Vec<String> {
        let now = now_secs();
        let taken: Vec<String> = {
            let mut grants = self.lock();
            grants
                .iter_mut()
                .filter(|g| g.user == user)
                .flat_map(|g| std::mem::take(&mut g.access_tokens))
                .filter(|(_, exp)| *exp > now)
                .map(|(jti, _)| jti)
                .collect()
        };
        if !taken.is_empty() {
            self.persist();
        }
        taken
    }

    /// Removes every grant of `user`, e.g. when the user is deleted.
    pub fn revoke_user(&self, user: &str) -> Vec<Grant> {
        let removed: Vec<Grant> = {
            let mut grants = self.lock();
            let (gone, kept) = grants.drain(..).partition(|g| g.user == user);
            *grants = kept;
            gone
        };
        if !removed.is_empty() {
            self.persist();
        }
        removed
    }

    fn persist(&self) {
        let Some(path) = &self.persist_path else {
            return;
        };
        let content = match serde_json::to_string_pretty(&*self.lock()) {
            Ok(c) => c,
            Err(e) => {
                warn!("failed to serialize OAuth grants: {e}");
                return;
            }
        };
        let tmp = path.with_extension("tmp");
        if let Err(e) = std::fs::write(&tmp, &content) {
            warn!("failed to write OAuth grants file {tmp:?}: {e}");
            return;
        }
        crate::auth::revocation::restrict_to_owner(&tmp);
        if let Err(e) = std::fs::rename(&tmp, path) {
            warn!("failed to replace OAuth grants file {path:?}: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_grant<'a>(user: &'a str) -> NewGrant<'a> {
        NewGrant {
            user,
            client_id: "client",
            client_name: Some("ChatGPT"),
            resource: "https://gw.example.com/v1/finance-db/",
            scope: "mcp",
        }
    }

    // @lat: [[oauth#Refresh tokens#Reuse revokes the grant]]
    #[test]
    fn rotation_and_reuse_detection() {
        let store = GrantStore::in_memory();
        let (first, id) = store.start(new_grant("dicky"), 3600);
        store.record_access_token(&id, "jti-1", now_secs() + 3600);

        assert_eq!(
            store.rotate(&first, "other-client", 3600),
            Err(RotateError::Invalid)
        );
        let (second, grant) = store.rotate(&first, "client", 3600).unwrap();
        assert_eq!(grant.id, id);
        assert_ne!(first, second);

        // The first token again: someone copied it. The grant is gone.
        match store.rotate(&first, "client", 3600) {
            Err(RotateError::Reused(grant)) => {
                assert_eq!(grant.live_access_tokens(), vec!["jti-1".to_string()])
            }
            other => panic!("expected reuse, got {other:?}"),
        }
        assert_eq!(
            store.rotate(&second, "client", 3600),
            Err(RotateError::Invalid)
        );
        assert!(store.list(None).is_empty());
    }

    #[test]
    fn persists_lists_and_revokes_by_user() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oauth_grants.json");
        let store = GrantStore::persistent(&path);
        let (token, _) = store.start(new_grant("dicky"), 3600);
        store.start(new_grant("alice"), 3600);
        assert!(!std::fs::read_to_string(&path).unwrap().contains(&token));

        let reloaded = GrantStore::persistent(&path);
        assert_eq!(reloaded.list(Some("dicky")).len(), 1);
        assert_eq!(reloaded.revoke_user("dicky").len(), 1);
        assert!(reloaded.rotate(&token, "client", 3600).is_err());
        assert_eq!(GrantStore::persistent(&path).list(None).len(), 1);
    }
}
