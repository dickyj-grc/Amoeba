//! Reads an identity provider's token claims into Amoeba's [`Claims`].
//!
//! Real IdPs put the same facts in different places: Entra has app roles in
//! `roles` and the tenant in `tid`, Keycloak nests roles under
//! `realm_access.roles`, Okta sends `groups`, Google sends no roles at all.
//! A [`Preset`] knows where each one keeps them, and `[auth.claims]` (or a
//! provider's `claims`) overrides any part of it.

use super::Claims;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

/// Where a known identity provider keeps the user id, name, roles and org.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    /// `sub`, `preferred_username`/`email`, top-level `roles`, `org_id`.
    #[default]
    Generic,
    /// Microsoft Entra ID (v2 tokens): `oid`, `preferred_username`, app
    /// `roles`, tenant `tid`.
    Entra,
    /// Keycloak: realm roles and the client's roles.
    Keycloak,
    /// Okta: `uid`, `email`, `groups`.
    Okta,
    /// Google: `sub`, `email`, Workspace domain `hd`; no roles.
    Google,
}

impl Preset {
    /// The provider's name for a sign-in button.
    pub fn display_name(self) -> &'static str {
        match self {
            Preset::Generic => "your identity provider",
            Preset::Entra => "Microsoft",
            Preset::Keycloak => "Keycloak",
            Preset::Okta => "Okta",
            Preset::Google => "Google",
        }
    }

    /// The issuer when the provider has only one.
    pub fn fixed_issuer(self) -> Option<&'static str> {
        match self {
            Preset::Google => Some("https://accounts.google.com"),
            _ => None,
        }
    }

    /// Scopes to ask for at sign-in, a refresh token included.
    pub fn scopes(self) -> Vec<String> {
        let scopes: &[&str] = match self {
            // Google returns a refresh token for access_type=offline instead.
            Preset::Google => &["openid", "email", "profile"],
            Preset::Okta => &["openid", "email", "profile", "groups", "offline_access"],
            _ => &["openid", "email", "profile", "offline_access"],
        };
        scopes.iter().map(|s| s.to_string()).collect()
    }

    /// Extra authorization request parameters.
    pub fn auth_params(self) -> Vec<(&'static str, &'static str)> {
        match self {
            // A refresh token every time, so a disabled account is noticed.
            Preset::Google => vec![("access_type", "offline"), ("prompt", "consent")],
            _ => Vec::new(),
        }
    }

    fn defaults(self) -> Defaults {
        let v = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        match self {
            Preset::Generic => Defaults {
                subject: v(&["sub"]),
                username: v(&["preferred_username", "email", "sub"]),
                roles: v(&["roles"]),
                org: v(&["org_id"]),
                jti: v(&["jti"]),
            },
            Preset::Entra => Defaults {
                // `sub` is different for every app; `oid` is the user.
                subject: v(&["oid", "sub"]),
                username: v(&["preferred_username", "upn", "email"]),
                roles: v(&["roles"]),
                org: v(&["tid"]),
                jti: v(&["jti", "uti"]),
            },
            Preset::Keycloak => Defaults {
                subject: v(&["sub"]),
                username: v(&["preferred_username", "email"]),
                roles: v(&["realm_access.roles", "resource_access.{client_id}.roles"]),
                org: v(&[]),
                jti: v(&["jti"]),
            },
            Preset::Okta => Defaults {
                // In an Okta access token `sub` is the login; `uid` the user.
                subject: v(&["uid", "sub"]),
                username: v(&["email", "preferred_username", "sub"]),
                roles: v(&["groups"]),
                org: v(&[]),
                jti: v(&["jti"]),
            },
            Preset::Google => Defaults {
                subject: v(&["sub"]),
                username: v(&["email"]),
                roles: v(&[]),
                org: v(&["hd"]),
                jti: v(&["jti"]),
            },
        }
    }
}

struct Defaults {
    subject: Vec<String>,
    username: Vec<String>,
    roles: Vec<String>,
    org: Vec<String>,
    jti: Vec<String>,
}

/// `[auth.claims]` or a provider's `claims`: each field replaces the
/// preset's. Paths are claim names, or dotted paths into nested objects
/// (`realm_access.roles`); `{client_id}` stands for the configured client.
#[derive(Debug, Clone, Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClaimSettings {
    /// Claims tried in order for the stable user id.
    pub subject: Option<Vec<String>>,
    /// Claims tried in order for the user name shown and stored.
    pub username: Option<Vec<String>>,
    /// Claims whose values are all roles (arrays or single strings).
    pub roles: Option<Vec<String>>,
    /// Claims tried in order for the organization.
    pub org: Option<Vec<String>>,
    /// The organization when the token names none. Default "default".
    pub default_org: Option<String>,
    /// IdP role or group -> Amoeba roles. When set, only mapped values
    /// become roles, so an IdP group cannot become `admin` by its name.
    #[serde(default)]
    pub role_map: HashMap<String, Vec<String>>,
    /// Roles when the token carries none of the `roles` claims.
    pub default_roles: Option<Vec<String>>,
}

/// A preset with its overrides applied.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimMapping {
    pub preset: Preset,
    subject: Vec<String>,
    username: Vec<String>,
    roles: Vec<String>,
    org: Vec<String>,
    jti: Vec<String>,
    default_org: String,
    role_map: HashMap<String, Vec<String>>,
    default_roles: Vec<String>,
}

impl Default for ClaimMapping {
    fn default() -> Self {
        Self::new(Preset::Generic, &ClaimSettings::default(), None)
    }
}

impl ClaimMapping {
    pub fn new(preset: Preset, settings: &ClaimSettings, client_id: Option<&str>) -> Self {
        let d = preset.defaults();
        let fill = |paths: Vec<String>| -> Vec<String> {
            paths
                .into_iter()
                .filter_map(|p| match (p.contains("{client_id}"), client_id) {
                    (false, _) => Some(p),
                    (true, Some(id)) => Some(p.replace("{client_id}", id)),
                    (true, None) => None,
                })
                .collect()
        };
        Self {
            preset,
            subject: fill(settings.subject.clone().unwrap_or(d.subject)),
            username: fill(settings.username.clone().unwrap_or(d.username)),
            roles: fill(settings.roles.clone().unwrap_or(d.roles)),
            org: fill(settings.org.clone().unwrap_or(d.org)),
            jti: d.jti,
            default_org: settings
                .default_org
                .clone()
                .unwrap_or_else(|| "default".to_string()),
            role_map: settings.role_map.clone(),
            default_roles: settings.default_roles.clone().unwrap_or_default(),
        }
    }

    /// The stable user id, from the first subject claim present.
    pub fn subject(&self, claims: &Value) -> Option<String> {
        first_string(claims, &self.subject)
    }

    /// The user's name, from the first username claim present.
    pub fn username(&self, claims: &Value) -> Option<String> {
        first_string(claims, &self.username)
    }

    pub fn org(&self, claims: &Value) -> String {
        first_string(claims, &self.org).unwrap_or_else(|| self.default_org.clone())
    }

    /// The roles the token grants, or `None` when it carries none of the
    /// role claims (so the user's stored roles, or the defaults, apply).
    pub fn idp_roles(&self, claims: &Value) -> Option<Vec<String>> {
        let mut found = false;
        let mut raw = Vec::new();
        for path in &self.roles {
            if let Some(v) = lookup(claims, path) {
                found = true;
                raw.extend(strings(v));
            }
        }
        if !found {
            return None;
        }
        let mut roles: Vec<String> = if self.role_map.is_empty() {
            raw
        } else {
            raw.iter()
                .filter_map(|r| self.role_map.get(r))
                .flatten()
                .cloned()
                .collect()
        };
        roles.sort();
        roles.dedup();
        Some(roles)
    }

    pub fn default_roles(&self) -> &[String] {
        &self.default_roles
    }

    /// Roles for a token verified in JWKS mode: the token's, else the defaults.
    pub fn roles(&self, claims: &Value) -> Vec<String> {
        self.idp_roles(claims)
            .unwrap_or_else(|| self.default_roles.clone())
    }

    /// Amoeba's view of a verified IdP access token. A token without a
    /// `jti` (Entra uses `uti`, some IdPs none) gets one from its hash, so
    /// it can still be revoked.
    pub fn to_claims(&self, claims: &Value, token: &str) -> Result<Claims, String> {
        let sub = self.subject(claims).ok_or_else(|| {
            format!(
                "token has no subject claim (looked for {})",
                self.subject.join(", ")
            )
        })?;
        let exp = claims
            .get("exp")
            .and_then(Value::as_u64)
            .ok_or("token has no exp claim")? as usize;
        let jti = first_string(claims, &self.jti).unwrap_or_else(|| token_id(token));
        Ok(Claims {
            sub,
            org_id: Some(self.org(claims)),
            roles: self.roles(claims),
            exp,
            jti,
            ..Default::default()
        })
    }
}

/// A stable id for a token that has no `jti`: a hash of the token.
pub fn token_id(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

/// A claim by name, or by dotted path into nested objects. The exact name
/// wins, so namespaced claims like `https://example.com/roles` work.
pub fn lookup<'a>(claims: &'a Value, path: &str) -> Option<&'a Value> {
    if let Some(v) = claims.get(path) {
        return Some(v);
    }
    let mut cur = claims;
    for part in path.split('.') {
        cur = cur.get(part)?;
    }
    Some(cur)
}

fn first_string(claims: &Value, paths: &[String]) -> Option<String> {
    paths.iter().find_map(|p| {
        let v = lookup(claims, p)?;
        match v {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    })
}

fn strings(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) if !s.is_empty() => vec![s.clone()],
        Value::Array(items) => items
            .iter()
            .filter_map(|i| i.as_str().filter(|s| !s.is_empty()).map(String::from))
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mapping(preset: Preset) -> ClaimMapping {
        ClaimMapping::new(preset, &ClaimSettings::default(), Some("amoeba"))
    }

    // @lat: [[users#Identity providers#Claim presets]]
    #[test]
    fn presets_read_real_provider_tokens() {
        // Entra v2 access token: app roles, oid, tid, uti and no jti.
        let entra = json!({
            "aud": "api://amoeba", "iss": "https://login.microsoftonline.com/t1/v2.0",
            "oid": "00000000-0000-0000-0000-00000000000a", "sub": "pairwise",
            "preferred_username": "ana@corp.example", "roles": ["analyst"],
            "tid": "t1", "uti": "AbC", "exp": 2000000000u64
        });
        let c = mapping(Preset::Entra).to_claims(&entra, "tok").unwrap();
        assert_eq!(c.sub, "00000000-0000-0000-0000-00000000000a");
        assert_eq!(c.roles, ["analyst"]);
        assert_eq!(c.org_id.as_deref(), Some("t1"));
        assert_eq!(c.jti, "AbC");

        // Keycloak: realm and client roles, nested.
        let keycloak = json!({
            "sub": "u1", "preferred_username": "ana", "exp": 2000000000u64, "jti": "j",
            "realm_access": { "roles": ["offline_access", "analyst"] },
            "resource_access": { "amoeba": { "roles": ["deployer"] }, "other": { "roles": ["x"] } }
        });
        let c = mapping(Preset::Keycloak)
            .to_claims(&keycloak, "tok")
            .unwrap();
        assert_eq!(c.roles, ["analyst", "deployer", "offline_access"]);
        assert_eq!(c.org_id.as_deref(), Some("default"));

        // Okta: groups, uid, and the login as sub.
        let okta = json!({
            "sub": "ana@corp.example", "uid": "00u1", "groups": ["Everyone", "analyst"],
            "exp": 2000000000u64, "jti": "AT.1"
        });
        let c = mapping(Preset::Okta).to_claims(&okta, "tok").unwrap();
        assert_eq!(c.sub, "00u1");
        assert_eq!(c.roles, ["Everyone", "analyst"]);
    }

    #[test]
    fn a_token_without_roles_or_jti_still_maps() {
        let m = ClaimMapping::new(
            Preset::Google,
            &ClaimSettings {
                default_roles: Some(vec!["viewer".into()]),
                ..Default::default()
            },
            None,
        );
        let google =
            json!({ "sub": "1", "email": "a@x.example", "hd": "x.example", "exp": 2000000000u64 });
        let c = m.to_claims(&google, "the-token").unwrap();
        assert_eq!(c.roles, ["viewer"]);
        assert_eq!(c.org_id.as_deref(), Some("x.example"));
        assert_eq!(c.jti, token_id("the-token"));
        assert_ne!(token_id("a"), token_id("b"));
    }

    #[test]
    fn role_map_keeps_only_mapped_values() {
        let m = ClaimMapping::new(
            Preset::Entra,
            &ClaimSettings {
                roles: Some(vec!["roles".into(), "groups".into()]),
                role_map: HashMap::from([
                    ("Amoeba.Admin".to_string(), vec!["admin".to_string()]),
                    ("grp-1".to_string(), vec!["analyst".to_string()]),
                ]),
                ..Default::default()
            },
            None,
        );
        let roles = m
            .idp_roles(&json!({ "roles": ["Amoeba.Admin", "admin"], "groups": ["grp-1", "grp-2"] }))
            .unwrap();
        assert_eq!(roles, ["admin", "analyst"]);
        // A group literally named "admin" is not mapped, so it is dropped.
        assert_eq!(
            m.idp_roles(&json!({ "roles": ["admin"] })).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(m.idp_roles(&json!({})), None);
    }

    #[test]
    fn namespaced_claims_are_read_by_exact_name() {
        let m = ClaimMapping::new(
            Preset::Generic,
            &ClaimSettings {
                roles: Some(vec!["https://amoeba.example/roles".into()]),
                ..Default::default()
            },
            None,
        );
        assert_eq!(
            m.idp_roles(&json!({ "https://amoeba.example/roles": "admin" })),
            Some(vec!["admin".to_string()])
        );
    }
}
