//! One-time authorization codes: in memory, 60 seconds, single use, tied to
//! the user, client, redirect URI, PKCE challenge and resource.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const CODE_TTL: Duration = Duration::from_secs(60);
/// Codes are only minted after a correct password, but a cap keeps memory
/// bounded anyway.
const MAX_LIVE_CODES: usize = 10_000;

#[derive(Debug, Clone)]
pub struct AuthCode {
    pub user: String,
    pub client_id: String,
    pub client_name: Option<String>,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub resource: String,
    pub scope: String,
    /// Unix seconds. A code from before the user's tokens were ended is not
    /// redeemed: the name may be someone else's by now.
    pub issued_at: u64,
}

#[derive(Default)]
pub struct CodeStore {
    codes: Mutex<HashMap<String, (AuthCode, Instant)>>,
}

impl CodeStore {
    pub fn issue(&self, code: AuthCode) -> Result<String, String> {
        self.issue_at(code, Instant::now())
    }

    fn issue_at(&self, code: AuthCode, now: Instant) -> Result<String, String> {
        let mut codes = self.codes.lock().unwrap_or_else(|e| e.into_inner());
        codes.retain(|_, (_, expires)| *expires > now);
        if codes.len() >= MAX_LIVE_CODES {
            return Err("too many sign-ins in progress; try again shortly".into());
        }
        let value = super::pkce::random_token(32);
        codes.insert(value.clone(), (code, now + CODE_TTL));
        Ok(value)
    }

    /// Removes the code and returns it when it has not expired. A second
    /// call with the same value always gets `None`.
    pub fn take(&self, value: &str) -> Option<AuthCode> {
        self.take_at(value, Instant::now())
    }

    /// Drops every code waiting to be redeemed for `user`.
    pub fn revoke_user(&self, user: &str) {
        self.codes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, (code, _)| code.user != user);
    }

    fn take_at(&self, value: &str, now: Instant) -> Option<AuthCode> {
        let (code, expires) = self
            .codes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(value)?;
        (expires > now).then_some(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> AuthCode {
        AuthCode {
            user: "dicky".into(),
            client_id: "https://claude.ai/client.json".into(),
            client_name: None,
            redirect_uri: "https://claude.ai/cb".into(),
            code_challenge: "x".repeat(43),
            resource: "https://gw.example.com/v1/finance-db/".into(),
            scope: "mcp".into(),
            issued_at: 0,
        }
    }

    #[test]
    fn a_code_works_once_and_expires() {
        let store = CodeStore::default();
        let now = Instant::now();
        let code = store.issue_at(sample(), now).unwrap();
        assert!(store.take_at(&code, now).is_some());
        assert!(store.take_at(&code, now).is_none());

        let late = store.issue_at(sample(), now).unwrap();
        assert!(store.take_at(&late, now + CODE_TTL).is_none());
    }
}
