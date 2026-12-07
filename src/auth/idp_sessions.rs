//! Each IdP user's latest refresh token from their identity provider, kept
//! in `idp_sessions.json` next to the catalog (owner-only, like
//! `users.json`). Amoeba uses it only to ask the IdP whether the account is
//! still active before it refreshes that user's AI app connections.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IdpSession {
    pub provider: String,
    pub refresh_token: String,
    /// Unix seconds.
    pub updated_at: u64,
}

#[derive(Default)]
pub struct IdpSessions {
    sessions: Mutex<HashMap<String, IdpSession>>,
    path: Option<PathBuf>,
}

impl IdpSessions {
    pub fn in_memory() -> Self {
        Self::default()
    }

    pub fn persistent(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let sessions = std::fs::read_to_string(&path)
            .ok()
            .and_then(|c| serde_json::from_str(&c).ok())
            .unwrap_or_default();
        Self {
            sessions: Mutex::new(sessions),
            path: Some(path),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, IdpSession>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self, user: &str) -> Option<IdpSession> {
        self.lock().get(user).cloned()
    }

    pub fn set(&self, user: &str, provider: &str, refresh_token: &str) {
        self.lock().insert(
            user.to_string(),
            IdpSession {
                provider: provider.to_string(),
                refresh_token: refresh_token.to_string(),
                updated_at: crate::auth::issued::now_secs(),
            },
        );
        self.persist();
    }

    pub fn remove(&self, user: &str) {
        if self.lock().remove(user).is_some() {
            self.persist();
        }
    }

    fn persist(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let content = match serde_json::to_string_pretty(&*self.lock()) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("cannot serialize IdP sessions: {e}");
                return;
            }
        };
        let tmp = path.with_extension("json.tmp");
        let written = std::fs::write(&tmp, content).and_then(|_| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
            }
            std::fs::rename(&tmp, path)
        });
        if let Err(e) = written {
            tracing::error!("cannot write {}: {e}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_survive_a_restart_and_are_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("idp_sessions.json");
        let s = IdpSessions::persistent(&path);
        s.set("ana@corp.example", "google", "rt-1");
        let again = IdpSessions::persistent(&path);
        assert_eq!(again.get("ana@corp.example").unwrap().refresh_token, "rt-1");
        again.remove("ana@corp.example");
        assert!(
            IdpSessions::persistent(&path)
                .get("ana@corp.example")
                .is_none()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
