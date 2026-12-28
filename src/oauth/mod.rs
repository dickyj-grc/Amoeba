//! Amoeba's own OAuth 2.1 authorization server, for MCP clients such as
//! ChatGPT and Claude: a person adds the service URL, signs in on Amoeba's
//! consent page, and the client gets a token for that one service.
//!
//! - [`crate::routing::oauth`] serves the endpoints: RFC 8414 metadata,
//!   `/oauth/authorize`, `/oauth/token`, optional `/oauth/register`, and the
//!   admin list of connected apps.
//! - Access tokens are HMAC JWTs with `kid` [`KID`], signed with a key
//!   derived from the gateway secret, and carry `aud` = the one service
//!   (`<public_url>/v1/<service>/`) they may be used on.
//! - Refresh tokens rotate on every use ([`grants`]).
//! - Clients are identified by a client ID metadata document ([`clients`]).

pub mod clients;
pub mod codes;
pub mod grants;
pub mod id_jag;
pub mod pkce;

use crate::auth::Claims;
use crate::config::settings::OAuthSettings;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;

/// `kid` on OAuth access tokens; [`crate::auth::JwtEngine::verify_token`]
/// picks [`verify_access_token`] by it.
pub const KID: &str = "amoeba-oauth";
/// The only scope: the user's roles inside the token decide the rest, and
/// `tool:<name>` permissions limit individual tools.
pub const SCOPE: &str = "mcp";

/// The claims of an OAuth access token.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AccessClaims {
    pub iss: String,
    pub sub: String,
    pub aud: String,
    pub exp: usize,
    pub iat: usize,
    pub jti: String,
    #[serde(default)]
    pub org_id: Option<String>,
    #[serde(default)]
    pub roles: Vec<String>,
    pub client_id: String,
    pub scope: String,
}

/// Access tokens use their own key, derived from the gateway secret, so an
/// access token can never pass as a console token or the other way round.
pub fn access_token_key(secret: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(b"amoeba-oauth-access-token-v1\0");
    hasher.update(secret);
    hasher.finalize().to_vec()
}

/// Verifies an OAuth access token and returns it as [`Claims`] with
/// `resource` and `client_id` set. The audience is checked by the proxy
/// against the service being called.
pub fn verify_access_token(secret: &[u8], token: &str) -> Result<Claims, String> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.validate_aud = false;
    validation.set_required_spec_claims(&["exp", "aud", "iss", "sub"]);
    let key = DecodingKey::from_secret(&access_token_key(secret))
        .map_err(|e| format!("OAuth access token failed: {e}"))?;
    let data = decode::<AccessClaims>(token, &key, &validation)
        .map_err(|e| format!("OAuth access token failed: {e}"))?;
    let c = data.claims;
    Ok(Claims {
        sub: c.sub,
        org_id: c.org_id,
        roles: c.roles,
        exp: c.exp,
        jti: c.jti,
        iat: Some(c.iat as u64),
        resource: Some(c.aud),
        client_id: Some(c.client_id),
        ..Default::default()
    })
}

pub struct OAuthServer {
    public_url: String,
    pub access_ttl_secs: u64,
    pub refresh_ttl_secs: u64,
    pub codes: codes::CodeStore,
    pub grants: grants::GrantStore,
    pub clients: clients::ClientRegistry,
    /// ID-JAG assertions already redeemed.
    pub assertions_seen: id_jag::ReplayCache,
    key: Vec<u8>,
}

impl OAuthServer {
    /// Builds the server from validated settings. State files live in
    /// `state_dir` (next to the catalog); `None` keeps everything in memory.
    pub fn new(
        settings: &OAuthSettings,
        secret: &[u8],
        state_dir: Option<&Path>,
    ) -> Result<Self, String> {
        let public_url = settings.validated_public_url()?;
        Ok(Self {
            public_url,
            access_ttl_secs: settings.access_token_ttl_seconds,
            refresh_ttl_secs: settings.refresh_token_ttl_days.saturating_mul(86_400),
            codes: Default::default(),
            grants: match state_dir {
                Some(dir) => grants::GrantStore::persistent(dir.join("oauth_grants.json")),
                None => grants::GrantStore::in_memory(),
            },
            clients: clients::ClientRegistry::new(
                clients::ClientPolicy {
                    allowed_hosts: settings.allowed_client_hosts.clone(),
                    allow_any: settings.allow_any_client,
                    registration: settings.dynamic_client_registration,
                    loopback_registration: settings.loopback_client_registration,
                },
                state_dir.map(|d| d.join("oauth_clients.json")),
            ),
            assertions_seen: Default::default(),
            key: access_token_key(secret),
        })
    }

    /// The issuer, which is also the gateway's public origin.
    pub fn issuer(&self) -> &str {
        &self.public_url
    }

    /// The resource (and access token audience) for a service.
    pub fn resource_for(&self, service: &str) -> String {
        format!("{}/v1/{service}/", self.public_url)
    }

    /// The service a `resource` parameter names: any URL under
    /// `<public_url>/v1/<service>/`, or `<public_url>/v1/<service>`.
    pub fn service_of_resource(&self, resource: &str) -> Option<String> {
        let rest = resource
            .strip_prefix(&self.public_url)?
            .strip_prefix("/v1/")?;
        let service = rest.split(['/', '?', '#']).next()?;
        (!service.is_empty()).then(|| service.to_string())
    }

    /// The resource (and audience) of the tool hub, `<public_url>/mcp/hub`.
    pub fn hub_resource(&self) -> String {
        format!("{}{}", self.public_url, crate::routing::hub::HUB_PATH)
    }

    pub fn is_hub_resource(&self, resource: &str) -> bool {
        resource.trim_end_matches('/') == self.hub_resource()
    }

    /// The canonical form of a `resource` parameter: the hub, or a service's
    /// `<public_url>/v1/<service>/`.
    pub fn canonical_resource(&self, resource: &str) -> Option<String> {
        if self.is_hub_resource(resource) {
            return Some(self.hub_resource());
        }
        self.service_of_resource(resource)
            .map(|s| self.resource_for(&s))
    }

    /// Signs an access token for `user` on `resource`.
    pub fn issue_access_token(
        &self,
        user: &str,
        org_id: Option<&str>,
        roles: &[String],
        client_id: &str,
        resource: &str,
        scope: &str,
    ) -> Result<(String, AccessClaims), String> {
        let now = crate::auth::issued::now_secs();
        let claims = AccessClaims {
            iss: self.public_url.clone(),
            sub: user.to_string(),
            aud: resource.to_string(),
            iat: now as usize,
            exp: (now + self.access_ttl_secs) as usize,
            jti: uuid::Uuid::new_v4().to_string(),
            org_id: org_id.map(String::from),
            roles: roles.to_vec(),
            client_id: client_id.to_string(),
            scope: scope.to_string(),
        };
        let header = Header {
            kid: Some(KID.to_string()),
            ..Header::new(Algorithm::HS256)
        };
        let key = EncodingKey::from_secret(&self.key)
            .map_err(|e| format!("failed to sign access token: {e}"))?;
        let token = encode(&header, &claims, &key)
            .map_err(|e| format!("failed to sign access token: {e}"))?;
        Ok((token, claims))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> OAuthServer {
        OAuthServer::new(
            &OAuthSettings {
                enabled: true,
                public_url: Some("https://gw.example.com".into()),
                ..Default::default()
            },
            b"secret",
            None,
        )
        .unwrap()
    }

    #[test]
    fn maps_resources_to_services() {
        let s = server();
        assert_eq!(
            s.resource_for("finance-db"),
            "https://gw.example.com/v1/finance-db/"
        );
        for r in [
            "https://gw.example.com/v1/finance-db/",
            "https://gw.example.com/v1/finance-db",
            "https://gw.example.com/v1/finance-db/mcp",
        ] {
            assert_eq!(
                s.service_of_resource(r).as_deref(),
                Some("finance-db"),
                "{r}"
            );
        }
        assert!(
            s.service_of_resource("https://evil.example/v1/finance-db/")
                .is_none()
        );
        assert!(
            s.service_of_resource("https://gw.example.com/v1/")
                .is_none()
        );
        assert!(
            s.service_of_resource("https://gw.example.com.evil/v1/x/")
                .is_none()
        );
    }

    #[test]
    fn access_tokens_verify_only_with_their_own_key() {
        let s = server();
        let (token, _) = s
            .issue_access_token(
                "dicky",
                Some("org"),
                &["analyst".into()],
                "c",
                &s.resource_for("db"),
                SCOPE,
            )
            .unwrap();
        let claims = verify_access_token(b"secret", &token).unwrap();
        assert_eq!(claims.sub, "dicky");
        assert_eq!(
            claims.resource.as_deref(),
            Some("https://gw.example.com/v1/db/")
        );
        assert!(verify_access_token(b"other", &token).is_err());
        // The plain gateway secret does not verify it either.
        let plain = crate::auth::jwt::local_engine("secret");
        let mut v = plain.validation.clone();
        v.validate_aud = false;
        assert!(
            decode::<AccessClaims>(&token, &DecodingKey::from_secret(b"secret").unwrap(), &v)
                .is_err()
        );
    }
}
