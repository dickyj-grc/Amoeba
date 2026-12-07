//! Identity Assertion JWT Authorization Grants (ID-JAG,
//! draft-ietf-oauth-identity-assertion-authz-grant), the token type behind
//! MCP's Enterprise-Managed Authorization.
//!
//! An admin allows an AI app (say Claude) to use Amoeba once, in the
//! company IdP (say Okta). When a person uses it, the app trades their SSO
//! session at the IdP for an ID-JAG naming Amoeba as its audience, and posts
//! it to `/oauth/token` with `grant_type=urn:ietf:params:oauth:grant-type:jwt-bearer`.
//! No consent screen: the IdP already decided. Amoeba checks the IdP's
//! signature, the issuer is an `[[auth.providers]]` entry that lists the app
//! in `id_jag_clients`, the audience is Amoeba's issuer, and the assertion
//! was not used before, then issues an access token without a refresh token
//! (the app asks the IdP again, which refuses disabled people).

use crate::auth::providers::{Provider, Providers};
use base64::Engine;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
/// The `typ` header every ID-JAG carries.
pub const TYP: &str = "oauth-id-jag+jwt";
/// Assertions live minutes; anything longer is refused.
const MAX_LIFETIME_SECS: u64 = 600;
const SEEN_MAX: usize = 100_000;

/// IDs of assertions already used, until they expire.
#[derive(Default)]
pub struct ReplayCache {
    seen: Mutex<HashMap<String, u64>>,
}

impl ReplayCache {
    /// Records `key` until `exp`; false when it was seen before.
    pub fn first_use(&self, key: &str, exp: u64) -> bool {
        let now = crate::auth::issued::now_secs();
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        if seen.len() >= SEEN_MAX {
            seen.retain(|_, e| *e > now);
        }
        if seen.get(key).is_some_and(|e| *e > now) {
            return false;
        }
        seen.insert(key.to_string(), exp);
        true
    }
}

/// A checked assertion.
pub struct Assertion {
    pub provider: Arc<Provider>,
    pub claims: Value,
    pub client_id: String,
    /// The `resource` claim, when the IdP set one.
    pub resource: Option<String>,
}

/// The issuer an unverified JWT claims, to pick the key to check it with.
fn claimed_issuer(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    v.get("iss")?.as_str().map(String::from)
}

/// Checks an ID-JAG for `audience` (Amoeba's issuer). `client_id` is the
/// form's, when the client sent one; it must match the assertion's.
pub async fn verify(
    providers: &Providers,
    replay: &ReplayCache,
    audience: &str,
    token: &str,
    client_id: Option<&str>,
) -> Result<Assertion, String> {
    let issuer = claimed_issuer(token).ok_or("the assertion is not a JWT with an issuer")?;
    let provider = providers
        .id_jag_provider(&issuer)
        .ok_or_else(|| format!("assertions from {issuer} are not accepted"))?
        .clone();
    let claims = provider
        .client
        .verify(token, &[audience.to_string()], Some(TYP))
        .await?;
    let assertion_client = claims
        .get("client_id")
        .and_then(Value::as_str)
        .ok_or("the assertion has no client_id")?
        .to_string();
    if client_id.is_some_and(|c| c != assertion_client) {
        return Err("the assertion was issued to another client".into());
    }
    if !provider
        .settings
        .id_jag_clients
        .iter()
        .any(|c| c == &assertion_client)
    {
        return Err(format!(
            "client {assertion_client} is not in id_jag_clients for this IdP"
        ));
    }
    let jti = claims
        .get("jti")
        .and_then(Value::as_str)
        .ok_or("the assertion has no jti")?;
    let exp = claims.get("exp").and_then(Value::as_u64).unwrap_or(0);
    let iat = claims.get("iat").and_then(Value::as_u64).unwrap_or(0);
    let now = crate::auth::issued::now_secs();
    if exp.saturating_sub(iat.max(now.saturating_sub(60))) > MAX_LIFETIME_SECS + 60 {
        return Err("the assertion lives too long".into());
    }
    if !replay.first_use(&format!("{issuer}\u{0}{jti}"), exp + 60) {
        return Err("the assertion was already used".into());
    }
    let resource = match claims.get("resource") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Array(a)) => a.first().and_then(Value::as_str).map(String::from),
        _ => None,
    };
    Ok(Assertion {
        provider,
        claims,
        client_id: assertion_client,
        resource,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_assertion_is_used_once() {
        let cache = ReplayCache::default();
        let exp = crate::auth::issued::now_secs() + 300;
        assert!(cache.first_use("iss\0a", exp));
        assert!(!cache.first_use("iss\0a", exp));
        assert!(cache.first_use("iss\0b", exp));
    }

    #[test]
    fn reads_the_claimed_issuer() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"iss":"https://idp.example"}"#);
        assert_eq!(
            claimed_issuer(&format!("h.{payload}.s")).as_deref(),
            Some("https://idp.example")
        );
        assert_eq!(claimed_issuer("junk"), None);
    }
}
