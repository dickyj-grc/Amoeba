//! Each IdP user's latest refresh token from their identity provider, kept
//! in `idp_sessions.json` next to the catalog (owner-only, like
//! `users.json`). Amoeba uses it only to ask the IdP whether the account is
//! still active: on a timer ([`crate::lifecycle::leaver`]) and before it
//! refreshes that user's AI app connections.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IdpSession {
    pub provider: String,
    pub refresh_token: String,
    /// Unix seconds.
    pub updated_at: u64,
}

/// Leaves the token out, so it cannot end up in a log.
impl std::fmt::Debug for IdpSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdpSession")
            .field("provider", &self.provider)
            .field("updated_at", &self.updated_at)
            .finish_non_exhaustive()
    }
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
            // The start checked that it opens ([`crate::sealed::check`]).
            .and_then(|c| crate::sealed::open(crate::sealed::IDP_SESSIONS, &c).ok())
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
        let mut sessions = self.lock();
        sessions.insert(
            user.to_string(),
            IdpSession {
                provider: provider.to_string(),
                refresh_token: refresh_token.to_string(),
                updated_at: crate::auth::issued::now_secs(),
            },
        );
        self.persist(&sessions);
    }

    pub fn remove(&self, user: &str) {
        let mut sessions = self.lock();
        if sessions.remove(user).is_some() {
            self.persist(&sessions);
        }
    }

    /// Removes `user`'s session if it is still `session`, and not that of a
    /// newer sign-in.
    pub fn remove_if(&self, user: &str, session: &IdpSession) {
        let mut sessions = self.lock();
        if sessions.get(user) == Some(session) {
            sessions.remove(user);
            self.persist(&sessions);
        }
    }

    /// Takes the locked sessions, so that saves happen in the order of the
    /// changes: an older one written last would lose a newer token.
    fn persist(&self, sessions: &HashMap<String, IdpSession>) {
        let Some(path) = &self.path else {
            return;
        };
        let content = match serde_json::to_string_pretty(sessions) {
            Ok(c) => crate::sealed::seal(crate::sealed::IDP_SESSIONS, &c),
            Err(e) => {
                tracing::error!("cannot serialize IdP sessions: {e}");
                return;
            }
        };
        let tmp = path.with_extension("json.tmp");
        let written =
            super::users::write_private(&tmp, &content).and_then(|()| std::fs::rename(&tmp, path));
        if let Err(e) = written {
            tracing::error!("cannot write {}: {e}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_session_is_not_removed_for_an_older_one() {
        let s = IdpSessions::in_memory();
        s.set("ana", "kc", "rt-1");
        let refused = s.get("ana").unwrap();
        s.set("ana", "kc", "rt-2");
        s.remove_if("ana", &refused);
        let current = s.get("ana").unwrap();
        assert_eq!(current.refresh_token, "rt-2");
        s.remove_if("ana", &current);
        assert!(s.get("ana").is_none());
        assert!(!format!("{current:?}").contains("rt-2"), "{current:?}");
    }

    /// A check refreshes several users at once. Were a new token missing from
    /// the file, its user would seem to have left after a restart.
    #[test]
    fn a_save_waits_for_the_one_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("idp_sessions.json");
        let s = IdpSessions::persistent(&path);
        for round in 0..100 {
            let start = std::sync::Barrier::new(4);
            std::thread::scope(|scope| {
                for i in 0..4 {
                    let (s, start) = (&s, &start);
                    scope.spawn(move || {
                        start.wait();
                        s.set(&format!("user{i}"), "kc", &format!("rt-{round}"));
                    });
                }
            });
            let saved = IdpSessions::persistent(&path);
            for i in 0..4 {
                let session = saved.get(&format!("user{i}"));
                let token = session.map(|s| s.refresh_token);
                assert_eq!(token, Some(format!("rt-{round}")), "user{i}");
            }
        }
    }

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

    #[cfg(unix)]
    #[test]
    fn a_save_never_shows_the_tokens_to_others() {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("idp_sessions.json");
        let s = IdpSessions::persistent(&path);
        let tmp = path.with_extension("json.tmp");

        // Left by a save that was killed, and open in someone else's hands.
        std::fs::write(&tmp, "").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut held = std::fs::File::open(&tmp).unwrap();
        s.set("ana", "kc", "rt-secret");
        let mut seen = String::new();
        held.read_to_string(&mut seen).unwrap();
        assert!(
            !seen.contains("rt-secret"),
            "written into a file others hold"
        );

        // Nor is there a moment in a save when others could open it.
        let done = AtomicBool::new(false);
        let shown = std::thread::scope(|scope| {
            let watch = scope.spawn(|| {
                let mut shown = 0;
                while !done.load(Ordering::Relaxed) {
                    let mode = std::fs::metadata(&tmp).map(|m| m.permissions().mode());
                    shown += usize::from(mode.is_ok_and(|m| m & 0o077 != 0));
                }
                shown
            });
            for i in 0..500 {
                s.set("ana", "kc", &format!("rt-{i}"));
            }
            done.store(true, Ordering::Relaxed);
            watch.join().unwrap()
        });
        assert_eq!(shown, 0, "times the new file was open to others");
    }
}
