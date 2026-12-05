//! Who may ask for tokens: clients identified by a Client ID Metadata
//! Document (an HTTPS URL that serves the client's JSON, the MCP spec's
//! default), or, when enabled, clients registered with Dynamic Client
//! Registration (RFC 7591).
//!
//! Registration comes in two strengths. A client whose every redirect URI is
//! on loopback (an RFC 8252 native app such as Gemini CLI, which cannot use
//! a metadata document) may register by default: its codes can only reach
//! the signing-in person's own machine. Registering an HTTPS redirect needs
//! `dynamic_client_registration = true`.
//!
//! The client chooses its metadata URL, so it is fetched only through
//! [`crate::net::url_guard`]: HTTPS, a public address, 5 s, 64 KB.

use crate::net::url_guard::{self, GuardError};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::warn;

const CACHE_TTL: Duration = Duration::from_secs(3 * 3600);
const MAX_REGISTERED: usize = 500;
const MAX_REDIRECT_URIS: usize = 10;
pub const DCR_PREFIX: &str = "dcr_";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Client {
    pub client_id: String,
    #[serde(default)]
    pub client_name: Option<String>,
    pub redirect_uris: Vec<String>,
    #[serde(default)]
    pub client_uri: Option<String>,
}

impl Client {
    /// A name for the consent page: the document's name, else the host.
    pub fn display_name(&self) -> String {
        self.client_name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| {
                reqwest::Url::parse(&self.client_id)
                    .ok()
                    .and_then(|u| u.host_str().map(String::from))
                    .unwrap_or_else(|| self.client_id.clone())
            })
    }

    /// Redirect URIs are compared exactly, as OAuth 2.1 requires, except
    /// that a loopback redirect may use any port (RFC 8252 section 7.3).
    pub fn allows_redirect(&self, redirect_uri: &str) -> bool {
        self.redirect_uris
            .iter()
            .any(|r| r == redirect_uri || same_loopback_redirect(r, redirect_uri))
    }

    /// Whether every redirect URI goes back to the person's own machine.
    pub fn is_loopback_only(&self) -> bool {
        is_loopback_only(&self.redirect_uris)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    Unknown,
    NotAllowed(String),
    Invalid(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Unknown => write!(f, "unknown client"),
            ClientError::NotAllowed(m) | ClientError::Invalid(m) => write!(f, "{m}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClientPolicy {
    pub allowed_hosts: Vec<String>,
    pub allow_any: bool,
    /// Full Dynamic Client Registration, HTTPS redirects included.
    pub registration: bool,
    /// Registration for clients whose redirects are all on loopback.
    pub loopback_registration: bool,
}

pub struct ClientRegistry {
    policy: ClientPolicy,
    cache: Mutex<HashMap<String, (Client, Instant)>>,
    registered: Mutex<HashMap<String, Client>>,
    registered_path: Option<PathBuf>,
}

/// A redirect URI a registered client may use: HTTPS, or HTTP on loopback
/// for desktop clients; never a fragment.
pub fn acceptable_redirect_uri(uri: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(uri) else {
        return false;
    };
    if url.fragment().is_some() || !url.username().is_empty() {
        return false;
    }
    match url.scheme() {
        "https" => url.host_str().is_some(),
        "http" => matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    }
}

/// A request redirect matching a registered loopback redirect (`http://` on
/// `127.0.0.1`, `[::1]` or `localhost`) in everything but the port. Native apps
/// listen on whatever port the OS gives them (RFC 8252 section 7.3), and their
/// metadata documents list the callback without one: Claude Code registers
/// `http://localhost/callback`, Codex `http://127.0.0.1/callback`.
fn same_loopback_redirect(registered: &str, requested: &str) -> bool {
    let (Ok(registered), Ok(mut requested)) = (
        reqwest::Url::parse(registered),
        reqwest::Url::parse(requested),
    ) else {
        return false;
    };
    let loopback = matches!(
        registered.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]")
    );
    if registered.scheme() != "http"
        || requested.scheme() != "http"
        || !loopback
        || requested.host_str() != registered.host_str()
        || !requested.username().is_empty()
        || requested.password().is_some()
        || requested.fragment().is_some()
    {
        return false;
    }
    if requested.set_port(registered.port()).is_err() {
        return false;
    }
    requested == registered
}

/// A redirect URI on loopback: `http://localhost`, `127.0.0.1` or `[::1]`.
fn is_loopback_redirect(uri: &str) -> bool {
    reqwest::Url::parse(uri).is_ok_and(|u| {
        u.scheme() == "http" && matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
    })
}

fn is_loopback_only(uris: &[String]) -> bool {
    !uris.is_empty() && uris.iter().all(|u| is_loopback_redirect(u))
}

impl ClientRegistry {
    pub fn new(policy: ClientPolicy, registered_path: Option<PathBuf>) -> Self {
        let registered = registered_path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|c| serde_json::from_str::<Vec<Client>>(&c).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|c| (c.client_id.clone(), c))
            .collect();
        Self {
            policy,
            cache: Mutex::new(HashMap::new()),
            registered: Mutex::new(registered),
            registered_path,
        }
    }

    /// Whether `POST /oauth/register` is open in any form.
    pub fn registration_enabled(&self) -> bool {
        self.policy.registration || self.policy.loopback_registration
    }

    /// Whether a registered client may still sign in under the current
    /// policy: always with full registration, else only a loopback one.
    fn registration_allows(&self, client: &Client) -> bool {
        self.policy.registration || (self.policy.loopback_registration && client.is_loopback_only())
    }

    /// Adds a client document as if it had been fetched. Used by tests, and
    /// by operators who want to pin a client's metadata.
    pub fn preload(&self, client: Client) {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(client.client_id.clone(), (client, Instant::now()));
    }

    pub async fn resolve(&self, client_id: &str) -> Result<Client, ClientError> {
        if client_id.starts_with(DCR_PREFIX) {
            return self
                .registered
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(client_id)
                .filter(|c| self.registration_allows(c))
                .cloned()
                .ok_or(ClientError::Unknown);
        }
        if !client_id.starts_with("https://") {
            return Err(ClientError::Unknown);
        }
        if let Some((client, at)) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(client_id)
            .cloned()
            && at.elapsed() < CACHE_TTL
        {
            return Ok(client);
        }
        let client = self.fetch_metadata(client_id).await?;
        self.preload(client.clone());
        Ok(client)
    }

    async fn fetch_metadata(&self, client_id: &str) -> Result<Client, ClientError> {
        let limits = url_guard::Limits {
            allowed_hosts: if self.policy.allow_any {
                Vec::new()
            } else {
                self.policy.allowed_hosts.clone()
            },
            ..url_guard::Limits::default()
        };
        // An empty allow list with allow_any off means: no metadata clients.
        if !self.policy.allow_any && limits.allowed_hosts.is_empty() {
            return Err(ClientError::NotAllowed(
                "this gateway does not accept client metadata documents".into(),
            ));
        }
        let url = url_guard::check_url(client_id, &limits).map_err(|e| match e {
            GuardError::Url(m) => ClientError::NotAllowed(m),
            other => ClientError::Invalid(other.to_string()),
        })?;
        // The spec requires a path, so a whole site cannot pose as a client.
        if url.path() == "/" || url.path().is_empty() {
            return Err(ClientError::Invalid(
                "a client_id URL must have a path".into(),
            ));
        }
        let body = url_guard::fetch(client_id, &limits)
            .await
            .map_err(|e| ClientError::Invalid(format!("client metadata: {e}")))?;
        parse_metadata(client_id, &body)
    }

    /// Registers a client (RFC 7591) and returns it.
    pub fn register(
        &self,
        client_name: Option<String>,
        redirect_uris: Vec<String>,
    ) -> Result<Client, ClientError> {
        if !self.registration_enabled() {
            return Err(ClientError::NotAllowed(
                "dynamic client registration is turned off".into(),
            ));
        }
        if redirect_uris.is_empty() || redirect_uris.len() > MAX_REDIRECT_URIS {
            return Err(ClientError::Invalid(format!(
                "redirect_uris must list 1 to {MAX_REDIRECT_URIS} URIs"
            )));
        }
        if let Some(bad) = redirect_uris.iter().find(|u| !acceptable_redirect_uri(u)) {
            return Err(ClientError::Invalid(format!(
                "redirect URI '{bad}' must be https, or http on localhost"
            )));
        }
        if !self.policy.registration && !is_loopback_only(&redirect_uris) {
            return Err(ClientError::Invalid(
                "only apps that sign in through http://localhost or 127.0.0.1 can register here"
                    .into(),
            ));
        }
        let client = Client {
            client_id: format!("{DCR_PREFIX}{}", uuid::Uuid::new_v4().simple()),
            client_name: client_name.map(|n| n.chars().take(100).collect()),
            redirect_uris,
            client_uri: None,
        };
        let snapshot = {
            let mut registered = self.registered.lock().unwrap_or_else(|e| e.into_inner());
            if registered.len() >= MAX_REGISTERED {
                // Loopback apps such as Gemini CLI register again at every
                // sign-in and refresh without their registration, so an old
                // one can make room; open registration cannot lock them out.
                let old = registered
                    .values()
                    .filter(|c| c.is_loopback_only())
                    .map(|c| c.client_id.clone())
                    .min();
                match old {
                    Some(id) => {
                        registered.remove(&id);
                    }
                    None => {
                        return Err(ClientError::NotAllowed(
                            "too many registered clients".into(),
                        ));
                    }
                }
            }
            registered.insert(client.client_id.clone(), client.clone());
            registered.values().cloned().collect::<Vec<_>>()
        };
        if let Some(path) = &self.registered_path {
            match serde_json::to_string_pretty(&snapshot) {
                Ok(content) => {
                    if let Err(e) = std::fs::write(path, content) {
                        warn!("failed to write registered OAuth clients {path:?}: {e}");
                    }
                    crate::auth::revocation::restrict_to_owner(path);
                }
                Err(e) => warn!("failed to serialize registered OAuth clients: {e}"),
            }
        }
        Ok(client)
    }
}

/// Reads a client ID metadata document fetched from `client_id`.
pub fn parse_metadata(client_id: &str, body: &[u8]) -> Result<Client, ClientError> {
    let client: Client = serde_json::from_slice(body)
        .map_err(|e| ClientError::Invalid(format!("client metadata is not valid: {e}")))?;
    if client.client_id != client_id {
        return Err(ClientError::Invalid(
            "client metadata names a different client_id than its URL".into(),
        ));
    }
    if client.redirect_uris.is_empty() || client.redirect_uris.len() > MAX_REDIRECT_URIS {
        return Err(ClientError::Invalid(
            "client metadata must list redirect_uris".into(),
        ));
    }
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry(allow_any: bool, registration: bool) -> ClientRegistry {
        ClientRegistry::new(
            ClientPolicy {
                allowed_hosts: vec!["claude.ai".into()],
                allow_any,
                registration,
                loopback_registration: false,
            },
            None,
        )
    }

    #[test]
    fn metadata_must_name_its_own_url() {
        let url = "https://claude.ai/oauth/client.json";
        let doc = br#"{"client_id":"https://claude.ai/oauth/client.json","client_name":"Claude","redirect_uris":["https://claude.ai/cb"]}"#;
        let client = parse_metadata(url, doc).unwrap();
        assert_eq!(client.display_name(), "Claude");
        assert!(client.allows_redirect("https://claude.ai/cb"));
        assert!(!client.allows_redirect("https://claude.ai/cb/"));
        assert!(parse_metadata("https://evil.example/client.json", doc).is_err());
    }

    // @lat: [[oauth#Clients#Metadata URLs are guarded]]
    #[tokio::test]
    async fn refuses_hosts_off_the_list_and_private_addresses() {
        let strict = registry(false, false);
        assert!(matches!(
            strict.resolve("https://evil.example/client.json").await,
            Err(ClientError::NotAllowed(_))
        ));
        let open = registry(true, false);
        for url in [
            "https://127.0.0.1/client.json",
            "https://10.0.0.8/client.json",
            "https://localhost/client.json",
        ] {
            assert!(
                matches!(open.resolve(url).await, Err(ClientError::Invalid(_))),
                "{url}"
            );
        }
        assert!(open.resolve("http://claude.ai/client.json").await.is_err());
        assert!(open.resolve("https://claude.ai/").await.is_err());
    }

    #[tokio::test]
    async fn registration_is_off_unless_enabled() {
        let off = registry(false, false);
        assert!(
            off.register(None, vec!["https://app.example/cb".into()])
                .is_err()
        );

        let on = registry(false, true);
        assert!(
            on.register(None, vec!["javascript:alert(1)".into()])
                .is_err()
        );
        assert!(
            on.register(None, vec!["http://evil.example/cb".into()])
                .is_err()
        );
        let client = on
            .register(
                Some("Old client".into()),
                vec!["http://localhost:3000/cb".into()],
            )
            .unwrap();
        assert_eq!(on.resolve(&client.client_id).await.unwrap(), client);
        assert!(off.resolve(&client.client_id).await.is_err());
    }

    fn loopback_only_registry() -> ClientRegistry {
        ClientRegistry::new(
            ClientPolicy {
                allowed_hosts: Vec::new(),
                allow_any: false,
                registration: false,
                loopback_registration: true,
            },
            None,
        )
    }

    // @lat: [[oauth#Clients#Loopback redirects may use any port]]
    #[test]
    fn loopback_redirects_may_use_any_port() {
        // The metadata documents of Codex and Claude Code list portless
        // callbacks; each adds the port its listener got at sign-in.
        let codex = Client {
            client_id: "https://chatgpt.com/oauth/codex/client.json".into(),
            client_name: Some("Codex".into()),
            redirect_uris: vec![
                "http://127.0.0.1/callback".into(),
                "http://localhost/callback".into(),
            ],
            client_uri: None,
        };
        assert!(codex.allows_redirect("http://127.0.0.1:53124/callback"));
        assert!(codex.allows_redirect("http://127.0.0.1/callback"));
        assert!(codex.allows_redirect("http://localhost:53124/callback"));
        // Only the port is free: path, query, host and scheme match exactly.
        assert!(!codex.allows_redirect("http://127.0.0.1:53124/other"));
        assert!(!codex.allows_redirect("http://127.0.0.1:53124/callback?x=1"));
        assert!(!codex.allows_redirect("https://127.0.0.1:53124/callback"));
        assert!(!codex.allows_redirect("http://10.0.0.1:53124/callback"));
        assert!(!codex.allows_redirect("http://[::1]:53124/callback"));
        assert!(!codex.allows_redirect("http://user@127.0.0.1:53124/callback"));
        assert!(!codex.allows_redirect("http://127.0.0.1:53124/callback#x"));
        // A web redirect never gets the port rule.
        let web = Client {
            client_id: "https://claude.ai/oauth/client.json".into(),
            client_name: None,
            redirect_uris: vec!["https://claude.ai/cb".into()],
            client_uri: None,
        };
        assert!(!web.allows_redirect("https://claude.ai:8443/cb"));
    }

    #[tokio::test]
    async fn loopback_apps_register_without_opening_registration() {
        let local = loopback_only_registry();
        assert!(local.registration_enabled());
        // Gemini CLI's request: one localhost callback on an OS-given port.
        let gemini = local
            .register(
                Some("Gemini CLI MCP Client".into()),
                vec!["http://localhost:61234/oauth/callback".into()],
            )
            .unwrap();
        assert_eq!(local.resolve(&gemini.client_id).await.unwrap(), gemini);
        // Any HTTPS redirect still needs full registration.
        for uris in [
            vec!["https://app.example/cb".to_string()],
            vec![
                "https://vscode.dev/redirect".to_string(),
                "http://127.0.0.1:33418/".to_string(),
            ],
        ] {
            assert!(matches!(
                local.register(None, uris),
                Err(ClientError::Invalid(_))
            ));
        }
        // A web client registered under full registration stops working
        // when only loopback registration is left on.
        let web = registry(false, true)
            .register(None, vec!["https://app.example/cb".into()])
            .unwrap();
        local
            .registered
            .lock()
            .unwrap()
            .insert(web.client_id.clone(), web.clone());
        assert!(local.resolve(&web.client_id).await.is_err());
        // With both kinds off, the loopback app is unknown too.
        let off = registry(false, false);
        off.registered
            .lock()
            .unwrap()
            .insert(gemini.client_id.clone(), gemini.clone());
        assert!(off.resolve(&gemini.client_id).await.is_err());
    }

    #[test]
    fn a_full_registry_makes_room_by_dropping_an_old_loopback_app() {
        let local = loopback_only_registry();
        for _ in 0..MAX_REGISTERED + 5 {
            local
                .register(None, vec!["http://localhost:5555/oauth/callback".into()])
                .unwrap();
        }
        assert_eq!(local.registered.lock().unwrap().len(), MAX_REGISTERED);
    }
}
