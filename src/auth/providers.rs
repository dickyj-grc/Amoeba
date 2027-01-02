//! "Sign in with Google, Microsoft or Keycloak": the identity providers in
//! `[[auth.providers]]`, the sign-ins in flight, creating users on first
//! sign-in, and asking the IdP whether an account is still active: on a
//! timer ([`crate::lifecycle::leaver`]) and before its AI app connections
//! are refreshed.

use super::claims_map::ClaimMapping;
use super::idp_sessions::{IdpSession, IdpSessions};
use super::oidc::{self, TokenError};
use super::users::{IdpLink, User, UserStore};
use crate::config::settings::ProviderSettings;
use crate::oauth::pkce::{random_token, s256};
use crate::routing::oauth::AuthorizeParams;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// How long a person has to finish signing in at the IdP.
const PENDING_TTL: Duration = Duration::from_secs(600);
const PENDING_MAX: usize = 2_000;
/// A good answer from the IdP is reused this long, so several connections
/// refreshing together ask once. Clearly less than a minute, the shortest time
/// between two checks for people who left, so that the next one asks again.
const ACTIVE_CACHE: Duration = Duration::from_secs(50);
/// Refusals that say nothing about the account: of Amoeba's own request (RFC
/// 6749 section 5.2), such as for a wrong or expired client secret, or by an
/// IdP in trouble.
const NOT_ABOUT_THE_ACCOUNT: &[&str] = &[
    "invalid_client",
    "unauthorized_client",
    "invalid_request",
    "unsupported_grant_type",
    "invalid_scope",
    "server_error",
    "temporarily_unavailable",
    // Keycloak, to everyone, while the realm is disabled.
    "access_denied",
    oidc::NO_ERROR_CODE,
];

pub struct Provider {
    pub settings: ProviderSettings,
    pub mapping: ClaimMapping,
    pub client: oidc::Client,
}

impl Provider {
    pub fn new(settings: &ProviderSettings) -> Result<Self, String> {
        let issuer = settings
            .issuer()
            .ok_or_else(|| format!("auth.providers '{}' needs issuer", settings.id))?;
        let secret = if settings.sign_in_enabled() {
            settings.resolve_client_secret()?
        } else {
            String::new()
        };
        Ok(Self {
            mapping: ClaimMapping::new(
                settings.preset,
                &settings.claims,
                settings.client_id.as_deref(),
            ),
            client: oidc::Client::new(
                issuer,
                settings.client_id.clone().unwrap_or_default(),
                secret,
            ),
            settings: settings.clone(),
        })
    }

    pub fn id(&self) -> &str {
        &self.settings.id
    }

    /// Whether this account may sign in: an allowed email domain (or Google
    /// Workspace `hd`), and never an email the IdP says is unverified.
    fn admits(&self, claims: &Value) -> Result<(), String> {
        if claims.get("email_verified") == Some(&Value::Bool(false)) {
            return Err("the IdP has not verified this account's email".into());
        }
        let allowed = &self.settings.allowed_domains;
        if allowed.is_empty() {
            return Ok(());
        }
        let email_domain = claims
            .get("email")
            .and_then(Value::as_str)
            .and_then(|e| e.rsplit_once('@'))
            .map(|(_, d)| d.to_ascii_lowercase());
        let hd = claims
            .get("hd")
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase);
        let ok = allowed.iter().any(|d| {
            let d = d.to_ascii_lowercase();
            email_domain.as_deref() == Some(&d) || hd.as_deref() == Some(&d)
        });
        if ok {
            Ok(())
        } else {
            Err("this account's domain may not sign in here".into())
        }
    }
}

/// What a sign-in is for.
#[derive(Debug, Clone)]
pub enum Purpose {
    /// The web console: a console token in the URL fragment.
    Console,
    /// Connecting an AI app on the OAuth consent page: a code for it.
    OAuth(AuthorizeParams),
}

#[derive(Debug, Clone)]
pub struct Pending {
    pub provider: String,
    nonce: String,
    verifier: String,
    pub purpose: Purpose,
    created: Instant,
}

/// Whether an IdP still knows the account as active.
#[derive(Debug, PartialEq, Eq)]
pub enum Activity {
    Active,
    /// The IdP refused the account's refresh token `refused`: disabled,
    /// deleted or signed out everywhere. The user's access ends
    /// ([`crate::lifecycle::leaver`]).
    Left {
        reason: String,
        refused: IdpSession,
    },
    /// Nothing shows the account is still active, and nothing shows it is
    /// gone (never gave Amoeba a refresh token, must sign in again): its
    /// connections end, the user stays.
    Inactive(String),
    /// The IdP could not answer; try again later and keep the connection.
    Unavailable(String),
}

pub struct Providers {
    list: Vec<Arc<Provider>>,
    public_url: String,
    pending: Mutex<HashMap<String, Pending>>,
    pub sessions: IdpSessions,
    checked: Mutex<HashMap<String, Instant>>,
    /// How long a good answer from the IdP is reused.
    active_cache: Duration,
    user_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Providers {
    pub fn new(
        settings: &[ProviderSettings],
        public_url: &str,
        state_dir: Option<&Path>,
    ) -> Result<Self, String> {
        let list = settings
            .iter()
            .map(|s| Provider::new(s).map(Arc::new))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            list,
            public_url: public_url.trim_end_matches('/').to_string(),
            pending: Mutex::new(HashMap::new()),
            sessions: match state_dir {
                Some(dir) => IdpSessions::persistent(dir.join("idp_sessions.json")),
                None => IdpSessions::in_memory(),
            },
            checked: Mutex::new(HashMap::new()),
            active_cache: ACTIVE_CACHE,
            user_locks: Mutex::new(HashMap::new()),
        })
    }

    /// Changes how long a good answer from the IdP is reused (tests: zero).
    pub fn with_active_cache(mut self, d: Duration) -> Self {
        self.active_cache = d;
        self
    }

    pub fn get(&self, id: &str) -> Option<&Arc<Provider>> {
        self.list.iter().find(|p| p.id() == id)
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.list.iter().map(|p| p.id())
    }

    /// Providers with a sign-in button: `(id, name)`.
    pub fn sign_in_list(&self) -> Vec<(String, String)> {
        self.list
            .iter()
            .filter(|p| p.settings.sign_in_enabled())
            .map(|p| (p.id().to_string(), p.settings.display_name()))
            .collect()
    }

    /// The provider trusted for ID-JAG assertions from `issuer`.
    pub fn id_jag_provider(&self, issuer: &str) -> Option<&Arc<Provider>> {
        self.list.iter().find(|p| {
            !p.settings.id_jag_clients.is_empty() && p.client.issuer == issuer.trim_end_matches('/')
        })
    }

    pub fn id_jag_enabled(&self) -> bool {
        self.list
            .iter()
            .any(|p| !p.settings.id_jag_clients.is_empty())
    }

    pub fn redirect_uri(&self, id: &str) -> String {
        format!("{}/auth/oidc/{id}/callback", self.public_url)
    }

    /// Starts a sign-in and returns the IdP address to send the person to.
    pub async fn start(&self, id: &str, purpose: Purpose) -> Result<String, String> {
        let provider = self
            .get(id)
            .filter(|p| p.settings.sign_in_enabled())
            .ok_or("no such sign-in provider")?;
        let discovery = provider.client.discovery().await?;
        let endpoint = discovery
            .authorization_endpoint
            .as_deref()
            .ok_or("the IdP has no authorization endpoint")?;
        let state = random_token(24);
        let nonce = random_token(24);
        let verifier = random_token(48);
        let scopes = provider
            .settings
            .scopes
            .clone()
            .unwrap_or_else(|| provider.settings.preset.scopes())
            .join(" ");
        let mut url = reqwest::Url::parse(endpoint).map_err(|e| e.to_string())?;
        {
            let challenge = s256(&verifier);
            let redirect = self.redirect_uri(id);
            let mut q = url.query_pairs_mut();
            q.append_pair("response_type", "code")
                .append_pair("client_id", &provider.client.client_id)
                .append_pair("redirect_uri", &redirect)
                .append_pair("scope", &scopes)
                .append_pair("state", &state)
                .append_pair("nonce", &nonce)
                .append_pair("code_challenge", &challenge)
                .append_pair("code_challenge_method", "S256");
            for (k, v) in provider.settings.preset.auth_params() {
                q.append_pair(k, v);
            }
        }
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.retain(|_, p| p.created.elapsed() < PENDING_TTL);
        if pending.len() >= PENDING_MAX {
            return Err("too many sign-ins in progress; try again shortly".into());
        }
        pending.insert(
            state,
            Pending {
                provider: id.to_string(),
                nonce,
                verifier,
                purpose,
                created: Instant::now(),
            },
        );
        Ok(url.to_string())
    }

    /// The sign-in a callback's `state` belongs to, once.
    pub fn take_pending(&self, state: &str) -> Option<Pending> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending
            .remove(state)
            .filter(|p| p.created.elapsed() < PENDING_TTL)
    }

    /// Finishes a sign-in: swaps the code, checks the ID token, and creates
    /// or updates the user. Returns the username.
    pub async fn finish(
        &self,
        users_file: &str,
        pending: &Pending,
        code: &str,
    ) -> Result<String, String> {
        let provider = self.get(&pending.provider).ok_or("no such provider")?;
        let tokens = provider
            .client
            .exchange_code(code, &self.redirect_uri(provider.id()), &pending.verifier)
            .await
            .map_err(|e| format!("the IdP {e}"))?;
        let id_token = tokens.id_token.ok_or("the IdP returned no ID token")?;
        let claims = provider
            .client
            .verify_id_token(&id_token, Some(&pending.nonce))
            .await?;
        let username = provision(users_file, provider, &claims).await?;
        match tokens.refresh_token {
            Some(rt) => self.sessions.set(&username, provider.id(), &rt),
            None => {
                // Without one, the user's AI app connections cannot be
                // checked, so they will not refresh.
                warn!(user = %username, provider = %provider.id(), "the IdP gave no refresh token; AI app connections will need a new sign-in each hour");
                self.sessions.remove(&username);
            }
        }
        self.forget_check(&username);
        info!(user = %username, provider = %provider.id(), "🔐 signed in with an identity provider");
        Ok(username)
    }

    fn forget_check(&self, user: &str) {
        self.checked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(user);
    }

    /// Asks the IdP whether `user` is still active, with their refresh
    /// token. A refused token stays stored until the user is disabled, so a
    /// caller that could not do that is told again. Roles in a new ID token
    /// are applied to the user.
    pub async fn check_active(&self, users_file: &str, user: &str, link: &IdpLink) -> Activity {
        let Some(provider) = self.get(&link.provider) else {
            return Activity::Inactive(format!(
                "provider '{}' is no longer configured",
                link.provider
            ));
        };
        let lock = {
            let mut locks = self.user_locks.lock().unwrap_or_else(|e| e.into_inner());
            locks.entry(user.to_string()).or_default().clone()
        };
        let _one_at_a_time = lock.lock().await;
        if self
            .checked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(user)
            .is_some_and(|t| t.elapsed() < self.active_cache)
        {
            return Activity::Active;
        }
        let Some(session) = self
            .sessions
            .get(user)
            .filter(|s| s.provider == link.provider)
        else {
            return Activity::Inactive("no IdP session; sign in again".into());
        };
        match provider.client.refresh(&session.refresh_token).await {
            Ok(tokens) => {
                if let Some(rt) = tokens.refresh_token {
                    self.sessions.set(user, provider.id(), &rt);
                }
                if let Some(id_token) = tokens.id_token {
                    match provider.client.verify_id_token(&id_token, None).await {
                        Ok(claims) => {
                            if provider.mapping.subject(&claims).as_deref()
                                != Some(link.subject.as_str())
                            {
                                return Activity::Inactive(
                                    "the IdP answered for another account".into(),
                                );
                            }
                            if let Err(e) = sync_roles(users_file, provider, user, &claims).await {
                                warn!(user, "could not update roles from the IdP: {e}");
                            }
                        }
                        Err(e) => warn!(user, "ignoring the refreshed ID token: {e}"),
                    }
                }
                self.checked
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(user.to_string(), Instant::now());
                Activity::Active
            }
            Err(TokenError::Refused(e)) if e == "invalid_grant" => Activity::Left {
                reason: format!("the IdP refused the refresh ({e})"),
                refused: session,
            },
            Err(TokenError::Refused(e)) if NOT_ABOUT_THE_ACCOUNT.contains(&e.as_str()) => {
                Activity::Unavailable(format!("the IdP refused Amoeba's request ({e})"))
            }
            Err(TokenError::Refused(e)) => {
                Activity::Inactive(format!("the IdP refused the refresh ({e})"))
            }
            Err(TokenError::Unavailable(e)) => Activity::Unavailable(e),
        }
    }
}

/// A username from the IdP's: lowercase, only characters usernames allow.
fn clean_username(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@') {
                c
            } else {
                '-'
            }
        })
        .take(crate::routing::admin::MAX_USERNAME_LEN)
        .collect();
    cleaned
}

/// Creates the user on first sign-in, or finds them by their IdP account.
/// Roles from the token, when it carries any, replace the stored ones; a
/// new user without any gets the provider's `default_roles`.
///
/// Never enables a disabled user. One the IdP had refused passes, still
/// disabled: [`crate::state::AppState::restore_returned`] enables them if
/// this is their own sign-in.
pub async fn provision(
    users_file: &str,
    provider: &Provider,
    claims: &Value,
) -> Result<String, String> {
    provider.admits(claims)?;
    let subject = provider
        .mapping
        .subject(claims)
        .ok_or("the IdP token has no user id")?;
    let idp_roles = provider.mapping.idp_roles(claims);
    let org = provider.mapping.org(claims);
    let (_guard, file_lock) = crate::routing::admin::lock_users(users_file).await;
    let _file_lock = file_lock.map_err(|e| e.to_string())?;
    let mut store = UserStore::load(users_file).map_err(|e| e.to_string())?;
    let existing = store
        .find_linked(provider.id(), &subject)
        .map(|(name, _)| name.clone());
    let username = match existing {
        Some(name) => {
            let user = store.users.get_mut(&name).expect("just found");
            // Only an admin undoes an admin's disable.
            if user.is_disabled() && !user.may_return_by_sign_in() {
                return Err(format!("the account '{name}' is disabled"));
            }
            if let Some(roles) = idp_roles {
                user.roles = roles;
            }
            user.org_id = org;
            name
        }
        None => {
            let wanted = provider
                .mapping
                .username(claims)
                .map(|u| clean_username(&u))
                .filter(|u| !u.is_empty())
                .unwrap_or_else(|| clean_username(&format!("{subject}@{}", provider.id())));
            if store.users.contains_key(&wanted) {
                // Never take over an account the IdP did not create.
                return Err(format!(
                    "a user named '{wanted}' already exists and is not linked to this sign-in; \
                     an admin can delete or rename it"
                ));
            }
            store.users.insert(
                wanted.clone(),
                User {
                    password_hash: String::new(),
                    roles: idp_roles.unwrap_or_else(|| provider.mapping.default_roles().to_vec()),
                    org_id: org,
                    idp: Some(IdpLink {
                        provider: provider.id().to_string(),
                        subject,
                    }),
                    disabled: None,
                    tokens_valid_after: None,
                    sign_ins_valid_after: None,
                },
            );
            info!(user = %wanted, provider = %provider.id(), "created a user on first sign-in");
            wanted
        }
    };
    store.save(users_file).map_err(|e| e.to_string())?;
    Ok(username)
}

async fn sync_roles(
    users_file: &str,
    provider: &Provider,
    user: &str,
    claims: &Value,
) -> Result<(), String> {
    let Some(roles) = provider.mapping.idp_roles(claims) else {
        return Ok(());
    };
    let (_guard, file_lock) = crate::routing::admin::lock_users(users_file).await;
    let _file_lock = file_lock.map_err(|e| e.to_string())?;
    let mut store = UserStore::load(users_file).map_err(|e| e.to_string())?;
    let Some(u) = store.users.get_mut(user) else {
        return Ok(());
    };
    if u.roles != roles {
        u.roles = roles;
        store.save(users_file).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ana's provider, where nothing listens.
    fn unreachable_idp() -> (Providers, IdpLink) {
        let settings: ProviderSettings = serde_json::from_value(serde_json::json!({
            "id": "kc", "preset": "keycloak", "issuer": "http://127.0.0.1:1",
            "client_id": "amoeba", "client_secret": "s",
        }))
        .unwrap();
        let providers = Providers::new(&[settings], "https://gw.example.com", None).unwrap();
        providers.sessions.set("ana", "kc", "rt");
        let link = IdpLink {
            provider: "kc".into(),
            subject: "kc-user-1".into(),
        };
        (providers, link)
    }

    /// No answer is not a refusal.
    #[tokio::test]
    async fn an_unreachable_idp_is_not_a_refusal() {
        let (providers, link) = unreachable_idp();
        let activity = providers.check_active("unused.json", "ana", &link).await;
        assert!(matches!(activity, Activity::Unavailable(_)));
        assert!(providers.sessions.get("ana").is_some());
    }

    /// Checks a minute apart, the first of which took up to ten seconds.
    // @lat: [[users#People who left#The next check asks again]]
    #[tokio::test]
    async fn the_next_check_asks_again() {
        let (providers, link) = unreachable_idp();
        for (seconds_ago, reused) in [(5, true), (50, false), (60, false)] {
            let answered = Instant::now() - Duration::from_secs(seconds_ago);
            providers
                .checked
                .lock()
                .unwrap()
                .insert("ana".into(), answered);
            let activity = providers.check_active("unused.json", "ana", &link).await;
            let active = matches!(activity, Activity::Active);
            assert_eq!(active, reused, "{seconds_ago} seconds: {activity:?}");
        }
    }

    #[test]
    fn usernames_are_cleaned() {
        assert_eq!(
            clean_username(" Ana.Silva@Corp.Example "),
            "ana.silva@corp.example"
        );
        assert_eq!(clean_username("a b/c"), "a-b-c");
    }
}
