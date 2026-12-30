//! Unified JWT verification: local HMAC mode and remote JWKS mode.

pub mod claims_map;
pub mod delegation;
pub mod identity;
pub mod idp_sessions;
pub mod issued;
pub mod jwks;
pub mod jwt;
pub mod middleware;
pub mod oidc;
pub mod providers;
pub mod revocation;
pub mod users;

use jsonwebtoken::{DecodingKey, Validation, decode, decode_header};
use revocation::RevocationStore;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct Claims {
    pub sub: String,
    pub org_id: Option<String>,
    pub roles: Vec<String>,
    pub exp: usize,
    pub jti: String,
    /// When the token was issued (Unix seconds). Tokens issued before this
    /// field existed have none; for a user ever disabled they are refused
    /// ([`revocation::RevocationStore::check_user`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iat: Option<u64>,
    /// Services this token may be used on; absent means any. Set on tokens
    /// an app gets to call services for its caller ([`delegation`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub svc: Option<Vec<String>>,
    /// The app acting for the caller, on a delegated token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// The one service (`<public_url>/v1/<service>/`) an OAuth access token
    /// is for, from its `aud`. Set only by [`crate::oauth::verify_access_token`];
    /// such a token works on that service and nowhere else.
    #[serde(skip)]
    pub resource: Option<String>,
    /// The OAuth client the token was issued to.
    #[serde(skip)]
    pub client_id: Option<String>,
    /// What a personal token from `POST /auth/mcp-token` is for: `use`,
    /// `deploy` or `admin` ([`crate::routing::auth::TokenKind`]); `service`
    /// on a service token. Absent on sign-in, OAuth and delegated tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Set only on a service token an admin issued to set the main request
    /// ID ([`Claims::may_set_request_id`]). Signed with the token, so a
    /// caller cannot add it; absent everywhere else.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub request_id_authority: bool,
}

impl Claims {
    /// Whether this token's `x-request-id` becomes the main request ID
    /// instead of `client_request_id` ([`crate::metering::request_log`]).
    /// Only a service token issued with `request_id_authority` qualifies;
    /// delegated, OAuth, IdP and personal tokens never do.
    pub fn may_set_request_id(&self) -> bool {
        self.request_id_authority
            && self.kind.as_deref() == Some("service")
            && self.via.is_none()
            && self.svc.is_none()
            && self.resource.is_none()
            && self.client_id.is_none()
    }

    /// A console sign-in token: not a personal, OAuth, delegated or service
    /// token. Only these may mint personal tokens, so a token cannot be
    /// used to make a longer-lived or stronger one.
    /// Whether this token may use the admin API at all. A `use` personal
    /// token keeps its user's roles, `admin` included, so it reaches the apps
    /// those roles unlock, but the admin API refuses it. It also refuses a token
    /// an app got to call services for its caller ([`delegation`]): it is
    /// for those services only, and no longer shows the caller's `kind`.
    pub fn opens_admin_api(&self) -> bool {
        self.kind.as_deref() != Some("use") && self.svc.is_none() && self.via.is_none()
    }

    pub fn is_sign_in(&self) -> bool {
        self.kind.is_none()
            && self.svc.is_none()
            && self.via.is_none()
            && self.resource.is_none()
            && self.client_id.is_none()
    }
}

#[derive(Clone)]
pub enum AuthMode {
    LocalJwt {
        secret: Vec<u8>,
    },
    Jwks {
        jwks_url: String,
        cached_keys: Arc<RwLock<jsonwebtoken::jwk::JwkSet>>,
        /// Where this IdP keeps the user id, roles and org.
        mapping: Arc<claims_map::ClaimMapping>,
    },
}

#[derive(Clone)]
pub struct JwtEngine {
    pub mode: AuthMode,
    pub validation: Validation,
    pub revocation_store: Option<RevocationStore>,
}

impl JwtEngine {
    pub async fn verify_token(&self, token: &str) -> Result<Claims, String> {
        let kid = decode_header(token).ok().and_then(|h| h.kid);
        let delegated = kid.as_deref() == Some(delegation::KID);
        let oauth = kid.as_deref() == Some(crate::oauth::KID);
        let claims = match &self.mode {
            _ if delegated => delegation::verify(token)?,
            AuthMode::LocalJwt { secret } if oauth => {
                crate::oauth::verify_access_token(secret, token)?
            }
            AuthMode::Jwks { .. } if oauth => {
                return Err("OAuth access tokens are only issued in local mode".to_string());
            }
            AuthMode::LocalJwt { secret } => {
                let key = DecodingKey::from_secret(secret)
                    .map_err(|e| format!("Local HMAC failed: {}", e))?;
                decode::<Claims>(token, &key, &self.validation)
                    .map(|d| d.claims)
                    .map_err(|e| format!("Local HMAC failed: {}", e))?
            }
            AuthMode::Jwks {
                cached_keys,
                mapping,
                ..
            } => {
                let header = decode_header(token).map_err(|e| e.to_string())?;
                let kid = header.kid.ok_or("Token missing 'kid' header")?;

                let keys = cached_keys.read().await;
                let jwk = keys.find(&kid).ok_or("Key ID not found in JWKS cache")?;

                // Restrict verification to the algorithm the key is actually
                // advertised for, rather than accepting any algorithm the
                // engine-wide validation list permits for this key's family.
                let mut validation = self.validation.clone();
                if let Some(alg) = jwk.common.key_algorithm
                    && let Ok(alg) = alg.to_string().parse::<jsonwebtoken::Algorithm>()
                {
                    validation.algorithms = vec![alg];
                }

                let decoding_key = DecodingKey::from_jwk(jwk).map_err(|e| e.to_string())?;
                // Read as raw claims: real IdPs keep roles and ids in
                // different places, which the mapping knows.
                let raw = decode::<serde_json::Value>(token, &decoding_key, &validation)
                    .map(|d| d.claims)
                    .map_err(|e| format!("JWKS validation failed: {}", e))?;
                mapping.to_claims(&raw, token)?
            }
        };

        if let Some(store) = &self.revocation_store {
            if store.is_revoked(&claims.jti).await {
                return Err("Token has been revoked".to_string());
            }
            store.check_user(&claims)?;
        }

        Ok(claims)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{EncodingKey, Header, encode};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn local_engine(secret: &str) -> JwtEngine {
        JwtEngine {
            mode: AuthMode::LocalJwt {
                secret: secret.as_bytes().to_vec(),
            },
            validation: Validation::default(),
            revocation_store: None,
        }
    }

    fn sample_claims() -> Claims {
        let exp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .checked_add(Duration::from_secs(3600))
            .unwrap()
            .as_secs() as usize;

        Claims {
            sub: "user-1".into(),
            org_id: Some("org-1".into()),
            roles: vec!["admin".into()],
            exp,
            jti: "jti-1".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn verifies_valid_local_token() {
        let engine = local_engine("test-secret");
        let token = encode(
            &Header::default(),
            &sample_claims(),
            &EncodingKey::from_secret(b"test-secret").unwrap(),
        )
        .unwrap();

        let verified = engine.verify_token(&token).await.unwrap();
        assert_eq!(verified.sub, "user-1");
        assert_eq!(verified.roles, vec!["admin".to_string()]);
    }

    #[tokio::test]
    async fn rejects_token_signed_with_wrong_secret() {
        let engine = local_engine("test-secret");
        let token = encode(
            &Header::default(),
            &sample_claims(),
            &EncodingKey::from_secret(b"other-secret").unwrap(),
        )
        .unwrap();

        assert!(engine.verify_token(&token).await.is_err());
    }

    #[tokio::test]
    async fn rejects_malformed_token() {
        let engine = local_engine("test-secret");
        assert!(engine.verify_token("not-a-jwt").await.is_err());
    }
}
