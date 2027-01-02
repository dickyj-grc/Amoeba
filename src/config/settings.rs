//! Startup configuration from `config.toml`: bind address, auth mode, key
//! material, and state-file paths. Unlike `services.json` (hot-reloaded via
//! the file watcher), this file is read once at startup — it decides how the
//! server authenticates, which cannot change mid-process.

pub use crate::auth::claims_map::{ClaimSettings, Preset};
use serde::Deserialize;
use std::net::SocketAddr;

pub const DEFAULT_CONFIG_PATH: &str = "/etc/amoeba/config.toml";
/// Service catalog path, overridable with `AMOEBA_SERVICES_FILE`.
pub const DEFAULT_SERVICES_FILE: &str = "/etc/amoeba/services.json";
pub const DEFAULT_BIND_ADDR: &str = "0.0.0.0:8080";
pub const DEFAULT_USERS_FILE: &str = "/etc/amoeba/users.json";
pub const DEFAULT_REVOCATION_FILE: &str = "/etc/amoeba/revoked_tokens.json";
/// Where issued certificates and the ACME account key are kept, so a restart
/// reuses them instead of asking Let's Encrypt again.
pub const DEFAULT_ACME_CACHE_DIR: &str = "/etc/amoeba/acme";
pub const DEFAULT_HTTPS_BIND_ADDR: &str = "0.0.0.0:443";
pub const DEFAULT_HTTP_REDIRECT_BIND_ADDR: &str = "0.0.0.0:80";

pub const AUTH_MODE_LOCAL_JWT: &str = "local_jwt";
pub const AUTH_MODE_JWKS: &str = "jwks";

#[derive(Debug, Deserialize)]
pub struct AmoebaConfig {
    #[serde(default)]
    pub server: ServerSettings,
    #[serde(default)]
    pub auth: AuthSettings,
    /// Amoeba's own OAuth authorization server, so MCP clients such as
    /// ChatGPT and Claude can sign a person in ([`crate::oauth`]).
    #[serde(default)]
    pub oauth: OAuthSettings,
    /// The work ledger; absent means off ([`crate::ledger`]).
    #[serde(default)]
    pub ledger: Option<crate::ledger::LedgerSettings>,
    /// Prometheus `/metrics` on a listener of its own; absent means off
    /// ([`crate::metering::metrics`]).
    #[serde(default)]
    pub metrics: Option<MetricsSettings>,
}

/// `[metrics]` in `config.toml`: present turns `/metrics` on.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MetricsSettings {
    /// Where `/metrics` listens; loopback by default, apart from the API.
    #[serde(default = "default_metrics_bind_addr")]
    pub bind_addr: String,
    /// When set, a scrape must send `Authorization: Bearer <token>`.
    /// Required unless `bind_addr` is loopback.
    #[serde(default)]
    pub bearer_token: Option<String>,
}

pub const DEFAULT_METRICS_BIND_ADDR: &str = "127.0.0.1:9464";
/// The shortest `[metrics] bearer_token` accepted.
pub const MIN_METRICS_TOKEN_LEN: usize = 16;

fn default_metrics_bind_addr() -> String {
    DEFAULT_METRICS_BIND_ADDR.to_string()
}

impl MetricsSettings {
    /// From `AMOEBA_METRICS_BIND_ADDR` (and `AMOEBA_METRICS_BEARER_TOKEN`),
    /// for a start without `config.toml`; unset or empty means off.
    pub fn from_env(var: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let bind_addr = var("AMOEBA_METRICS_BIND_ADDR").filter(|v| !v.trim().is_empty())?;
        Some(MetricsSettings {
            bind_addr,
            bearer_token: var("AMOEBA_METRICS_BEARER_TOKEN").filter(|v| !v.is_empty()),
        })
    }

    pub fn validate(&self, api_bind_addr: &str) -> Result<(), String> {
        let addr = self.bind_addr.parse::<SocketAddr>().map_err(|e| {
            format!(
                "metrics.bind_addr '{}' is not a valid address: {e}",
                self.bind_addr
            )
        })?;
        if api_bind_addr.parse::<SocketAddr>().ok() == Some(addr) {
            return Err(format!(
                "metrics.bind_addr '{}' is server.bind_addr too; /metrics needs a listener of its own",
                self.bind_addr
            ));
        }
        if let Some(token) = &self.bearer_token
            && token.trim().len() < MIN_METRICS_TOKEN_LEN
        {
            return Err(format!(
                "metrics.bearer_token must be at least {MIN_METRICS_TOKEN_LEN} characters"
            ));
        }
        if self.bearer_token.is_none() && !addr.ip().is_loopback() {
            return Err(format!(
                "metrics.bind_addr '{}' is not loopback, so metrics.bearer_token is required \
                 (AMOEBA_METRICS_BEARER_TOKEN without a config file)",
                self.bind_addr
            ));
        }
        Ok(())
    }
}

/// `[oauth]` in `config.toml`. Off by default; local JWT mode only.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct OAuthSettings {
    #[serde(default)]
    pub enabled: bool,
    /// The fixed address clients reach Amoeba at, e.g.
    /// "https://gw.example.com". Redirects and token audiences are built from
    /// it, never from `X-Forwarded-Host`, which a caller can set.
    pub public_url: Option<String>,
    #[serde(default = "default_access_token_ttl")]
    pub access_token_ttl_seconds: u64,
    #[serde(default = "default_refresh_token_ttl")]
    pub refresh_token_ttl_days: u64,
    /// Hosts whose Client ID Metadata Documents are accepted. Ignored when
    /// `allow_any_client` is true.
    #[serde(default = "default_client_hosts")]
    pub allowed_client_hosts: Vec<String>,
    /// Accept a client ID metadata document from any public HTTPS host.
    #[serde(default)]
    pub allow_any_client: bool,
    /// `POST /oauth/register` (RFC 7591). Deprecated by the MCP spec in
    /// favour of client ID metadata documents; only for older clients.
    #[serde(default)]
    pub dynamic_client_registration: bool,
    /// `POST /oauth/register` for clients whose every redirect URI is on
    /// loopback (RFC 8252 native apps), such as Gemini CLI, which cannot use
    /// a client ID metadata document. On by default; the redirect can only
    /// reach the signing-in person's own machine.
    #[serde(default = "default_true")]
    pub loopback_client_registration: bool,
}

impl Default for OAuthSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            public_url: None,
            access_token_ttl_seconds: default_access_token_ttl(),
            refresh_token_ttl_days: default_refresh_token_ttl(),
            allowed_client_hosts: default_client_hosts(),
            allow_any_client: false,
            dynamic_client_registration: false,
            loopback_client_registration: true,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_access_token_ttl() -> u64 {
    3600
}

fn default_refresh_token_ttl() -> u64 {
    30
}

/// Where OpenAI's and Anthropic's MCP clients publish their client ID
/// metadata documents.
fn default_client_hosts() -> Vec<String> {
    [
        "chatgpt.com",
        "openai.com",
        "claude.ai",
        "claude.com",
        "anthropic.com",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

impl OAuthSettings {
    /// Checks the settings and returns `public_url` without a trailing slash.
    pub fn validated_public_url(&self) -> Result<String, String> {
        let raw = self
            .public_url
            .as_deref()
            .filter(|u| !u.trim().is_empty())
            .ok_or("oauth.public_url is required when oauth.enabled = true")?;
        let url = reqwest::Url::parse(raw.trim())
            .map_err(|e| format!("oauth.public_url '{raw}' is not a valid URL: {e}"))?;
        let host = url.host_str().unwrap_or_default();
        let local = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
        if url.scheme() != "https" && !(url.scheme() == "http" && local) {
            return Err(format!(
                "oauth.public_url '{raw}' must use https (http is allowed only for localhost)"
            ));
        }
        if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
            return Err(format!(
                "oauth.public_url '{raw}' must be an origin only, like https://gw.example.com"
            ));
        }
        if self.access_token_ttl_seconds == 0 || self.refresh_token_ttl_days == 0 {
            return Err("oauth token lifetimes must be greater than zero".to_string());
        }
        Ok(url.as_str().trim_end_matches('/').to_string())
    }
}

#[derive(Debug, Deserialize)]
pub struct ServerSettings {
    /// Address the HTTP listener binds to, e.g. "127.0.0.1:8080".
    #[serde(default = "default_bind_addr")]
    pub bind_addr: String,
    /// Parsed/kept for forward compatibility; only "standalone" exists today.
    pub mode: Option<String>,
    /// `[server.tls]`: serve HTTPS for a public domain with certificates
    /// from Let's Encrypt. Off when absent.
    pub tls: Option<TlsSettings>,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            bind_addr: default_bind_addr(),
            mode: None,
            tls: None,
        }
    }
}

/// `[server.tls]` in `config.toml`, or `AMOEBA_DOMAIN` / `AMOEBA_ACME_EMAIL`.
/// The plain listener on `bind_addr` stays on for internal traffic.
// @lat: [[gateway#Gateway#Built-in HTTPS]]
#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TlsSettings {
    /// The public name, e.g. "mcp.example.com"; its DNS must point here.
    pub domain: String,
    /// Contact for Let's Encrypt expiry and policy mail. Optional.
    pub acme_email: Option<String>,
    #[serde(default = "default_acme_cache_dir")]
    pub acme_cache_dir: String,
    /// Use Let's Encrypt's staging directory (untrusted certificates, high
    /// rate limits) while testing a setup.
    #[serde(default)]
    pub staging: bool,
    #[serde(default = "default_https_bind_addr")]
    pub https_bind_addr: String,
    /// Plain HTTP listener that redirects to HTTPS; "" turns it off.
    #[serde(default = "default_http_redirect_bind_addr")]
    pub http_redirect_bind_addr: String,
}

impl TlsSettings {
    /// Settings for `domain` with every other field at its default.
    pub fn for_domain(domain: &str, acme_email: Option<String>) -> Self {
        Self {
            domain: domain.trim().to_ascii_lowercase(),
            acme_email,
            acme_cache_dir: default_acme_cache_dir(),
            staging: false,
            https_bind_addr: default_https_bind_addr(),
            http_redirect_bind_addr: default_http_redirect_bind_addr(),
        }
    }

    /// Reads `AMOEBA_DOMAIN`, `AMOEBA_ACME_EMAIL`, `AMOEBA_ACME_STAGING`,
    /// `AMOEBA_ACME_CACHE_DIR`, `AMOEBA_HTTPS_BIND` and
    /// `AMOEBA_HTTP_REDIRECT_BIND`; `None` without a domain.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let domain = get("AMOEBA_DOMAIN").filter(|d| !d.trim().is_empty())?;
        let mut tls = Self::for_domain(
            &domain,
            get("AMOEBA_ACME_EMAIL").filter(|e| !e.trim().is_empty()),
        );
        tls.staging = get("AMOEBA_ACME_STAGING").is_some_and(|v| v == "1" || v == "true");
        if let Some(dir) = get("AMOEBA_ACME_CACHE_DIR").filter(|d| !d.is_empty()) {
            tls.acme_cache_dir = dir;
        }
        if let Some(addr) = get("AMOEBA_HTTPS_BIND").filter(|a| !a.is_empty()) {
            tls.https_bind_addr = addr;
        }
        if let Some(addr) = get("AMOEBA_HTTP_REDIRECT_BIND") {
            tls.http_redirect_bind_addr = addr;
        }
        Some(tls)
    }

    pub fn validate(&self) -> Result<(), String> {
        let d = &self.domain;
        let label_ok = |l: &str| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        };
        if d.len() > 253 || !d.contains('.') || !d.split('.').all(label_ok) {
            return Err(format!(
                "server.tls.domain '{d}' must be a plain DNS name like mcp.example.com \
                 (no scheme, port or path)"
            ));
        }
        if d.parse::<std::net::IpAddr>().is_ok() || d.split('.').all(|l| l.parse::<u8>().is_ok()) {
            return Err(format!(
                "server.tls.domain '{d}' is an IP address; Let's Encrypt needs a DNS name"
            ));
        }
        if let Some(email) = &self.acme_email
            && (!email.contains('@') || email.contains(char::is_whitespace))
        {
            return Err(format!(
                "server.tls.acme_email '{email}' is not an email address"
            ));
        }
        self.https_bind_addr.parse::<SocketAddr>().map_err(|e| {
            format!(
                "server.tls.https_bind_addr '{}' is not a valid address: {e}",
                self.https_bind_addr
            )
        })?;
        if !self.http_redirect_bind_addr.is_empty() {
            self.http_redirect_bind_addr
                .parse::<SocketAddr>()
                .map_err(|e| {
                    format!(
                        "server.tls.http_redirect_bind_addr '{}' is not a valid address: {e}",
                        self.http_redirect_bind_addr
                    )
                })?;
        }
        Ok(())
    }

    /// `https://<domain>`, the address clients reach the gateway at.
    pub fn public_url(&self) -> String {
        format!("https://{}", self.domain)
    }
}

fn default_acme_cache_dir() -> String {
    DEFAULT_ACME_CACHE_DIR.to_string()
}

fn default_https_bind_addr() -> String {
    DEFAULT_HTTPS_BIND_ADDR.to_string()
}

fn default_http_redirect_bind_addr() -> String {
    DEFAULT_HTTP_REDIRECT_BIND_ADDR.to_string()
}

#[derive(Debug, Deserialize)]
pub struct AuthSettings {
    /// "local_jwt" (issue/verify HMAC tokens locally) or "jwks" (verify tokens
    /// from an external identity provider via its JWKS endpoint).
    #[serde(default = "default_auth_mode")]
    pub mode: String,
    /// Expected `iss` claim. When set, tokens without a matching issuer are
    /// rejected. Optional in both modes.
    pub issuer: Option<String>,
    /// Expected `aud` claim. When set, tokens without a matching audience are
    /// rejected. Optional in both modes.
    pub audience: Option<String>,
    /// JWKS endpoint URL. Required when mode = "jwks".
    pub jwks_url: Option<String>,
    /// HMAC signing secret for local JWT mode. Either a literal secret or
    /// "env:VAR_NAME" to read it from an environment variable at startup —
    /// the latter is strongly preferred so secrets never live on disk.
    /// Required when mode = "local_jwt".
    pub jwt_secret: Option<String>,
    /// Username/password store backing POST /auth/login. Local JWT mode only.
    #[serde(default = "default_users_file")]
    pub users_file: String,
    /// Revoked token IDs (`jti`) are persisted here so revocations survive
    /// process restarts instead of reviving revoked tokens.
    #[serde(default = "default_revocation_file")]
    pub revocation_file: String,
    /// OAuth authorization servers that issue tokens for Amoeba's services,
    /// listed in their Protected Resource Metadata for MCP clients. Defaults
    /// to `issuer` in JWKS mode.
    #[serde(default)]
    pub authorization_servers: Vec<String>,
    /// JWKS mode: which identity provider issues the tokens, so Amoeba
    /// knows where it keeps roles, the user id and the org.
    #[serde(default)]
    pub preset: Preset,
    /// JWKS mode: overrides for the preset's claim mapping.
    #[serde(default)]
    pub claims: ClaimSettings,
    /// Local JWT mode: "Sign in with ..." identity providers, also trusted
    /// for ID-JAG assertions when they list `id_jag_clients`.
    #[serde(default)]
    pub providers: Vec<ProviderSettings>,
    /// How often, in minutes, to ask the identity providers whether the
    /// people who signed in with them are still active, and end the access
    /// of those who are not. 0 turns off this timer, not the same question
    /// asked before an AI app connection is refreshed.
    #[serde(default = "default_leaver_check_minutes")]
    pub leaver_check_minutes: u32,
}

impl Default for AuthSettings {
    fn default() -> Self {
        Self {
            mode: default_auth_mode(),
            issuer: None,
            audience: None,
            jwks_url: None,
            jwt_secret: None,
            users_file: default_users_file(),
            revocation_file: default_revocation_file(),
            authorization_servers: Vec::new(),
            preset: Preset::default(),
            claims: ClaimSettings::default(),
            providers: Vec::new(),
            leaver_check_minutes: default_leaver_check_minutes(),
        }
    }
}

/// `[[auth.providers]]`: an OpenID Connect provider people sign in with.
/// Users are created on first sign-in.
#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProviderSettings {
    /// URL-safe id, used in `/auth/oidc/<id>/callback`.
    pub id: String,
    /// Button label; defaults to the preset's name.
    pub name: Option<String>,
    #[serde(default)]
    pub preset: Preset,
    /// Defaults to the preset's when it has only one (Google).
    pub issuer: Option<String>,
    /// Needed for sign-in; not for an ID-JAG-only provider.
    pub client_id: Option<String>,
    /// A literal secret or "env:VAR_NAME".
    pub client_secret: Option<String>,
    /// Defaults to the preset's, a refresh token included.
    pub scopes: Option<Vec<String>>,
    /// Email domains (or Google Workspace `hd`) allowed to sign in.
    #[serde(default)]
    pub allowed_domains: Vec<String>,
    /// Let any account of a shared issuer (Google) sign in.
    #[serde(default)]
    pub allow_any_account: bool,
    /// OAuth clients (e.g. Claude's client ID) whose ID-JAG assertions from
    /// this provider `/oauth/token` accepts. Empty turns ID-JAG off.
    #[serde(default)]
    pub id_jag_clients: Vec<String>,
    #[serde(default)]
    pub claims: ClaimSettings,
}

impl ProviderSettings {
    pub fn issuer(&self) -> Option<String> {
        self.issuer
            .clone()
            .or_else(|| self.preset.fixed_issuer().map(String::from))
            .map(|i| i.trim_end_matches('/').to_string())
    }

    pub fn display_name(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| self.preset.display_name().to_string())
    }

    /// Sign-in is on when the client is configured.
    pub fn sign_in_enabled(&self) -> bool {
        self.client_id.is_some()
    }

    pub fn resolve_client_secret(&self) -> Result<String, String> {
        let raw = self
            .client_secret
            .as_deref()
            .ok_or_else(|| format!("auth.providers '{}' needs client_secret", self.id))?;
        match raw.strip_prefix("env:") {
            Some(var) => std::env::var(var).map_err(|_| {
                format!(
                    "environment variable '{var}' (auth.providers '{}' client_secret) is not set",
                    self.id
                )
            }),
            None => Ok(raw.to_string()),
        }
    }

    fn validate(&self) -> Result<(), String> {
        let id = &self.id;
        if id.is_empty()
            || id.len() > 32
            || !id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Err(format!(
                "auth.providers id '{id}' must be 1-32 lowercase letters, digits or '-'"
            ));
        }
        let issuer = self.issuer().ok_or_else(|| {
            format!("auth.providers '{id}' needs issuer (the IdP's OpenID issuer URL)")
        })?;
        check_https(&issuer, &format!("auth.providers '{id}' issuer"))?;
        if self.sign_in_enabled() {
            if self.client_secret.is_none() {
                return Err(format!("auth.providers '{id}' needs client_secret"));
            }
        } else if self.id_jag_clients.is_empty() {
            return Err(format!(
                "auth.providers '{id}' needs client_id for sign-in, or id_jag_clients"
            ));
        }
        // Anyone can have a Google account: say which ones may sign in.
        let shared = self.preset == Preset::Google || issuer == "https://accounts.google.com";
        if shared && self.allowed_domains.is_empty() && !self.allow_any_account {
            return Err(format!(
                "auth.providers '{id}': set allowed_domains (your Google Workspace domains), \
                 or allow_any_account = true to let every Google account sign in"
            ));
        }
        Ok(())
    }
}

/// `https`, or `http` on localhost.
fn check_https(raw: &str, what: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(raw).map_err(|e| format!("{what} '{raw}' is not a URL: {e}"))?;
    let local = matches!(
        url.host_str().unwrap_or_default(),
        "localhost" | "127.0.0.1" | "[::1]"
    );
    if url.scheme() == "https" || (url.scheme() == "http" && local) {
        Ok(())
    } else {
        Err(format!(
            "{what} '{raw}' must use https (http is allowed only for localhost)"
        ))
    }
}

impl AmoebaConfig {
    /// Reads and validates `config.toml` at `path`.
    pub fn load(path: &str) -> Result<Self, String> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read config file '{path}': {e}"))?;
        let mut config: AmoebaConfig =
            toml::from_str(&content).map_err(|e| format!("failed to parse '{path}': {e}"))?;
        // A domain from the environment applies when the file names none.
        if config.server.tls.is_none() {
            config.server.tls = TlsSettings::from_env(|k| std::env::var(k).ok());
        }
        let oauth_enabled_set = toml::from_str::<toml::Table>(&content)
            .ok()
            .and_then(|t| t.get("oauth")?.as_table()?.get("enabled").cloned())
            .is_some();
        config.apply_domain(oauth_enabled_set);
        config.validate()?;
        Ok(config)
    }

    /// With a public domain, the OAuth server's address defaults to
    /// `https://<domain>` and, in local JWT mode, the server turns on, so
    /// ChatGPT and Claude can sign in with one URL. An explicit
    /// `[oauth] enabled = false` (`oauth_enabled_set`) still wins.
    // @lat: [[gateway#Gateway#Built-in HTTPS#OAuth follows the domain]]
    pub fn apply_domain(&mut self, oauth_enabled_set: bool) {
        let Some(tls) = &self.server.tls else {
            return;
        };
        if self.oauth.public_url.is_none() {
            self.oauth.public_url = Some(tls.public_url());
        }
        if !oauth_enabled_set && self.auth.mode == AUTH_MODE_LOCAL_JWT {
            self.oauth.enabled = true;
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Some(mode) = &self.server.mode
            && mode != "standalone"
        {
            return Err(format!(
                "server.mode '{mode}' is not supported: only \"standalone\" exists today"
            ));
        }

        self.server.bind_addr.parse::<SocketAddr>().map_err(|e| {
            format!(
                "server.bind_addr '{}' is not a valid address: {e}",
                self.server.bind_addr
            )
        })?;

        if let Some(tls) = &self.server.tls {
            tls.validate()?;
        }
        if let Some(metrics) = &self.metrics {
            metrics.validate(&self.server.bind_addr)?;
        }

        match self.auth.mode.as_str() {
            AUTH_MODE_LOCAL_JWT => {
                if self.auth.jwt_secret.is_none() {
                    return Err(
                        "auth.jwt_secret is required when auth.mode = \"local_jwt\"".to_string()
                    );
                }
            }
            AUTH_MODE_JWKS => {
                // Without both, any token the IdP signs for any app would do.
                let issuer = self
                    .auth
                    .issuer
                    .as_deref()
                    .filter(|i| !i.trim().is_empty())
                    .ok_or(
                        "auth.issuer is required when auth.mode = \"jwks\": tokens from any \
                         other issuer must be refused",
                    )?;
                if self
                    .auth
                    .audience
                    .as_deref()
                    .is_none_or(|a| a.trim().is_empty())
                {
                    return Err(
                        "auth.audience is required when auth.mode = \"jwks\": the IdP's ID for \
                         Amoeba (Entra: the app ID URI, Okta: the authorization server's \
                         audience, Keycloak: the client ID), so tokens for other apps are refused"
                            .to_string(),
                    );
                }
                check_https(issuer, "auth.issuer")?;
                if let Some(url) = self.auth.jwks_url.as_deref().filter(|u| !u.is_empty()) {
                    check_https(url, "auth.jwks_url")?;
                }
                if !self.auth.providers.is_empty() {
                    return Err(
                        "auth.providers need auth.mode = \"local_jwt\": in JWKS mode your \
                         IdP signs people in itself"
                            .to_string(),
                    );
                }
            }
            other => {
                return Err(format!(
                    "auth.mode '{other}' is not supported: expected \"{AUTH_MODE_LOCAL_JWT}\" or \"{AUTH_MODE_JWKS}\""
                ));
            }
        }
        if self.oauth.enabled {
            // With an outside identity provider, that provider is the
            // authorization server; Amoeba keeps today's behaviour.
            if self.auth.mode != AUTH_MODE_LOCAL_JWT {
                return Err(
                    "oauth.enabled = true needs auth.mode = \"local_jwt\"; in JWKS mode point \
                     auth.authorization_servers at your identity provider instead"
                        .to_string(),
                );
            }
            self.oauth.validated_public_url()?;
        }
        let mut ids = std::collections::HashSet::new();
        for provider in &self.auth.providers {
            provider.validate()?;
            if !ids.insert(provider.id.as_str()) {
                return Err(format!("auth.providers id '{}' is used twice", provider.id));
            }
            if provider.sign_in_enabled() && self.oauth.public_url.is_none() {
                return Err(format!(
                    "auth.providers '{}' needs oauth.public_url (or a domain) for its \
                     sign-in callback address",
                    provider.id
                ));
            }
            if !provider.id_jag_clients.is_empty() && !self.oauth.enabled {
                return Err(format!(
                    "auth.providers '{}' lists id_jag_clients, which needs [oauth] enabled = true",
                    provider.id
                ));
            }
        }
        if !self.auth.providers.is_empty() && self.oauth.public_url.is_some() {
            self.oauth.validated_public_url()?;
        }
        Ok(())
    }

    /// The gateway's public origin for sign-in callbacks, when known.
    pub fn public_url(&self) -> Option<String> {
        self.oauth.validated_public_url().ok()
    }
}

/// The shortest signing secret the gateway starts with. Anyone who holds a
/// token can try shorter ones offline until one fits.
pub const MIN_JWT_SECRET_BYTES: usize = 32;

/// Starts of the placeholders in examples, this repository's old
/// `.env.example` included. They are public, so whoever knows them can sign a
/// token with any user and role.
const PLACEHOLDER_SECRETS: [&str; 2] = ["change_this", "change-me"];

/// Refuses a signing secret that others can know or guess. The error never
/// repeats the secret.
pub fn check_signing_secret(secret: &[u8]) -> Result<(), String> {
    const FIX: &str = "set a random one (openssl rand -hex 32); everyone signs in again after that";
    if PLACEHOLDER_SECRETS
        .iter()
        .any(|p| secret.to_ascii_lowercase().starts_with(p.as_bytes()))
    {
        return Err(format!(
            "the signing secret is the example value, which anyone can use to sign in as an admin; {FIX}"
        ));
    }
    if secret.len() < MIN_JWT_SECRET_BYTES {
        return Err(format!(
            "the signing secret has only {} bytes and needs at least {MIN_JWT_SECRET_BYTES}; {FIX}",
            secret.len()
        ));
    }
    Ok(())
}

impl AuthSettings {
    /// The HMAC signing secret, if it is one the gateway may use
    /// ([`check_signing_secret`]).
    // @lat: [[ops#Signing secret]]
    pub fn signing_secret(&self) -> Result<Vec<u8>, String> {
        let secret = self.resolve_jwt_secret()?;
        check_signing_secret(&secret)?;
        Ok(secret)
    }

    /// Resolves the HMAC signing secret, supporting "env:VAR_NAME" indirection.
    /// Fails when the referenced environment variable is unset — a missing
    /// secret must never silently degrade to a known default.
    pub fn resolve_jwt_secret(&self) -> Result<Vec<u8>, String> {
        let raw = self.jwt_secret.as_deref().ok_or_else(|| {
            "auth.jwt_secret is required when auth.mode = \"local_jwt\"".to_string()
        })?;

        if let Some(var) = raw.strip_prefix("env:") {
            std::env::var(var).map(String::into_bytes).map_err(|_| {
                format!("environment variable '{var}' (referenced by auth.jwt_secret) is not set")
            })
        } else {
            Ok(raw.as_bytes().to_vec())
        }
    }
}

fn default_bind_addr() -> String {
    DEFAULT_BIND_ADDR.to_string()
}

fn default_auth_mode() -> String {
    AUTH_MODE_LOCAL_JWT.to_string()
}

fn default_users_file() -> String {
    DEFAULT_USERS_FILE.to_string()
}

fn default_revocation_file() -> String {
    DEFAULT_REVOCATION_FILE.to_string()
}

fn default_leaver_check_minutes() -> u32 {
    15
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_jwt_toml(extra: &str) -> String {
        format!(
            r#"
            [server]
            bind_addr = "127.0.0.1:9090"

            [auth]
            mode = "local_jwt"
            jwt_secret = "test-secret"
            {extra}
            "#
        )
    }

    // @lat: [[ops#Signing secret#Weak secrets are refused]]
    #[test]
    fn example_and_short_signing_secrets_are_refused() {
        let check = |s: &str| check_signing_secret(s.as_bytes());
        for public in [
            "change_this_to_a_long_random_string",
            "CHANGE_THIS_to_a_long_random_string",
            "change-me-in-production-please-do-it-now",
        ] {
            let err = check(public).unwrap_err();
            assert!(err.contains("example value"), "{err}");
            assert!(!err.contains(public), "{err}");
        }
        let err = check(&"k".repeat(31)).unwrap_err();
        assert!(err.contains("31 bytes"), "{err}");
        assert!(check("").is_err());
        assert!(check(&"k".repeat(32)).is_ok());
    }

    #[test]
    fn parses_local_jwt_mode_with_defaults() {
        let config: AmoebaConfig = toml::from_str(&local_jwt_toml("")).unwrap();
        config.validate().unwrap();
        assert_eq!(config.server.bind_addr, "127.0.0.1:9090");
        assert_eq!(config.auth.mode, AUTH_MODE_LOCAL_JWT);
        assert_eq!(config.auth.users_file, DEFAULT_USERS_FILE);
        assert_eq!(config.auth.revocation_file, DEFAULT_REVOCATION_FILE);
        assert!(config.auth.issuer.is_none());
    }

    #[test]
    fn parses_jwks_mode_with_issuer_and_audience() {
        let config: AmoebaConfig = toml::from_str(
            r#"
            [auth]
            mode = "jwks"
            jwks_url = "https://auth.example.com/.well-known/jwks.json"
            issuer = "https://auth.example.com"
            audience = "amoeba-compute"
            "#,
        )
        .unwrap();
        config.validate().unwrap();
        assert_eq!(
            config.auth.jwks_url.as_deref(),
            Some("https://auth.example.com/.well-known/jwks.json")
        );
        assert_eq!(
            config.auth.issuer.as_deref(),
            Some("https://auth.example.com")
        );
    }

    // @lat: [[users#Identity providers#JWKS mode checks issuer and audience]]
    #[test]
    fn jwks_mode_needs_issuer_and_audience() {
        let parse = |extra: &str| {
            toml::from_str::<AmoebaConfig>(&format!("[auth]\nmode = \"jwks\"\n{extra}"))
                .unwrap()
                .validate()
        };
        assert!(parse("issuer = \"https://idp.example\"\n").is_err());
        assert!(parse("audience = \"api://amoeba\"\n").is_err());
        assert!(parse("issuer = \"http://idp.example\"\naudience = \"a\"\n").is_err());
        // jwks_url is optional: it comes from the issuer's discovery document.
        parse("issuer = \"https://idp.example\"\naudience = \"a\"\npreset = \"entra\"\n").unwrap();
        let config: AmoebaConfig = toml::from_str(
            "[auth]\nmode = \"jwks\"\nissuer = \"https://kc.example/realms/x\"\naudience = \"amoeba\"\npreset = \"keycloak\"\n[auth.claims]\ndefault_roles = [\"viewer\"]\nrole_map = { \"amoeba-admins\" = [\"admin\"] }\n",
        )
        .unwrap();
        config.validate().unwrap();
        assert_eq!(config.auth.preset, Preset::Keycloak);
        assert_eq!(config.auth.claims.role_map["amoeba-admins"], ["admin"]);
    }

    #[test]
    fn people_who_left_are_checked_every_15_minutes_unless_set() {
        let minutes = |toml: &str| {
            toml::from_str::<AmoebaConfig>(toml)
                .map(|c| c.auth.leaver_check_minutes)
                .ok()
        };
        assert_eq!(minutes(""), Some(15));
        assert_eq!(minutes("[auth]\nmode = \"local_jwt\"\n"), Some(15));
        assert_eq!(minutes("[auth]\nleaver_check_minutes = 5\n"), Some(5));
        assert_eq!(minutes("[auth]\nleaver_check_minutes = 0\n"), Some(0));
        assert_eq!(minutes("[auth]\nleaver_check_minutes = -1\n"), None);
    }

    // @lat: [[users#Identity providers#Provider settings are checked]]
    #[test]
    fn providers_are_checked() {
        let parse = |provider: &str, oauth: &str| {
            toml::from_str::<AmoebaConfig>(&format!(
                "[auth]\njwt_secret = \"x\"\n[[auth.providers]]\n{provider}\n{oauth}"
            ))
            .unwrap()
            .validate()
        };
        let public = "[oauth]\npublic_url = \"https://gw.example.com\"\n";
        parse(
            "id = \"google\"\npreset = \"google\"\nclient_id = \"c\"\nclient_secret = \"s\"\nallowed_domains = [\"corp.example\"]",
            public,
        )
        .unwrap();
        // Any Google account would do: refused unless asked for.
        assert!(
            parse(
                "id = \"google\"\npreset = \"google\"\nclient_id = \"c\"\nclient_secret = \"s\"",
                public
            )
            .is_err()
        );
        // Keycloak has no fixed issuer.
        assert!(
            parse(
                "id = \"kc\"\npreset = \"keycloak\"\nclient_id = \"c\"\nclient_secret = \"s\"",
                public
            )
            .is_err()
        );
        // Sign-in needs a callback address.
        assert!(
            parse(
                "id = \"ms\"\npreset = \"entra\"\nissuer = \"https://login.microsoftonline.com/t/v2.0\"\nclient_id = \"c\"\nclient_secret = \"s\"",
                ""
            )
            .is_err()
        );
        // ID-JAG needs the OAuth server.
        assert!(
            parse(
                "id = \"okta\"\npreset = \"okta\"\nissuer = \"https://corp.okta.com\"\nid_jag_clients = [\"https://claude.ai/c\"]",
                public
            )
            .is_err()
        );
        parse(
            "id = \"okta\"\npreset = \"okta\"\nissuer = \"https://corp.okta.com\"\nid_jag_clients = [\"https://claude.ai/c\"]",
            "[oauth]\nenabled = true\npublic_url = \"https://gw.example.com\"\n",
        )
        .unwrap();
        assert!(parse("id = \"Bad Id\"\nissuer = \"https://x.example\"\nclient_id = \"c\"\nclient_secret = \"s\"", public).is_err());
    }

    #[test]
    fn defaults_bind_addr_and_auth_mode_when_omitted() {
        let config: AmoebaConfig = toml::from_str(
            r#"
            [auth]
            jwt_secret = "x"
            "#,
        )
        .unwrap();
        config.validate().unwrap();
        assert_eq!(config.server.bind_addr, DEFAULT_BIND_ADDR);
        assert_eq!(config.auth.mode, AUTH_MODE_LOCAL_JWT);
    }

    #[test]
    fn rejects_unknown_auth_mode() {
        let config: AmoebaConfig = toml::from_str(
            r#"
            [auth]
            mode = "oauth2"
            "#,
        )
        .unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_jwks_mode_without_url() {
        let config: AmoebaConfig = toml::from_str(
            r#"
            [auth]
            mode = "jwks"
            "#,
        )
        .unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_local_jwt_mode_without_secret() {
        let config: AmoebaConfig = toml::from_str(
            r#"
            [auth]
            mode = "local_jwt"
            "#,
        )
        .unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_invalid_bind_addr() {
        let config: AmoebaConfig = toml::from_str(
            r#"
            [server]
            bind_addr = "not-an-address"

            [auth]
            jwt_secret = "x"
            "#,
        )
        .unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_unknown_server_mode() {
        let config: AmoebaConfig = toml::from_str(
            r#"
            [server]
            mode = "cluster"

            [auth]
            jwt_secret = "x"
            "#,
        )
        .unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn resolves_literal_secret() {
        let mut auth = AuthSettings {
            mode: AUTH_MODE_LOCAL_JWT.into(),
            issuer: None,
            audience: None,
            jwks_url: None,
            jwt_secret: Some("literal-secret".into()),
            users_file: DEFAULT_USERS_FILE.into(),
            revocation_file: DEFAULT_REVOCATION_FILE.into(),
            authorization_servers: Vec::new(),
            ..Default::default()
        };
        assert_eq!(auth.resolve_jwt_secret().unwrap(), b"literal-secret");

        auth.jwt_secret = Some("env:AMOEBA_TEST_JWT_SECRET_RESOLVE".into());
        // SAFETY: no other test in this binary reads or writes this variable;
        // it exists only to exercise the "env:" indirection.
        unsafe { std::env::set_var("AMOEBA_TEST_JWT_SECRET_RESOLVE", "from-env") };
        assert_eq!(auth.resolve_jwt_secret().unwrap(), b"from-env");

        auth.jwt_secret = Some("env:AMOEBA_TEST_JWT_SECRET_MISSING".into());
        assert!(auth.resolve_jwt_secret().is_err());
    }

    #[test]
    fn oauth_is_off_by_default_and_needs_a_public_url() {
        let config: AmoebaConfig = toml::from_str(&local_jwt_toml("")).unwrap();
        assert!(!config.oauth.enabled);
        assert!(!config.oauth.allowed_client_hosts.is_empty());

        let config: AmoebaConfig = toml::from_str(&format!(
            "{}\n[oauth]\nenabled = true\n",
            local_jwt_toml("")
        ))
        .unwrap();
        assert!(config.validate().is_err());

        let config: AmoebaConfig = toml::from_str(&format!(
            "{}\n[oauth]\nenabled = true\npublic_url = \"https://gw.example.com/\"\n",
            local_jwt_toml("")
        ))
        .unwrap();
        config.validate().unwrap();
        assert_eq!(
            config.oauth.validated_public_url().unwrap(),
            "https://gw.example.com"
        );
    }

    #[test]
    fn oauth_public_url_must_be_an_https_origin() {
        let check = |url: &str| {
            OAuthSettings {
                enabled: true,
                public_url: Some(url.into()),
                ..Default::default()
            }
            .validated_public_url()
        };
        assert!(check("http://gw.example.com").is_err());
        assert!(check("https://gw.example.com/amoeba").is_err());
        assert!(check("https://gw.example.com/?x=1").is_err());
        assert!(check("http://localhost:8080").is_ok());
    }

    #[test]
    fn oauth_needs_local_jwt_mode() {
        let config: AmoebaConfig = toml::from_str(
            r#"
            [auth]
            mode = "jwks"
            jwks_url = "https://auth.example.com/jwks.json"
            issuer = "https://auth.example.com"
            audience = "amoeba"

            [oauth]
            enabled = true
            public_url = "https://gw.example.com"
            "#,
        )
        .unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn example_config_file_is_valid() {
        let config = AmoebaConfig::load("config/config.example.toml")
            .expect("config/config.example.toml must parse and validate");
        assert_eq!(config.auth.mode, AUTH_MODE_JWKS);
    }

    fn with_domain(extra: &str) -> AmoebaConfig {
        let content = local_jwt_toml(&format!(
            "[server.tls]\ndomain = \"mcp.example.com\"\n{extra}"
        ));
        let mut config: AmoebaConfig = toml::from_str(&content).unwrap();
        let explicit = content.contains("enabled");
        config.apply_domain(explicit);
        config
    }

    // @lat: [[gateway#Gateway#Built-in HTTPS#OAuth follows the domain]]
    #[test]
    fn a_domain_turns_on_oauth_at_its_https_address_unless_told_not_to() {
        let config = with_domain("");
        config.validate().unwrap();
        let tls = config.server.tls.as_ref().unwrap();
        assert_eq!(tls.acme_cache_dir, DEFAULT_ACME_CACHE_DIR);
        assert_eq!(tls.https_bind_addr, DEFAULT_HTTPS_BIND_ADDR);
        assert!(config.oauth.enabled);
        assert_eq!(
            config.oauth.public_url.as_deref(),
            Some("https://mcp.example.com")
        );

        let off = with_domain("[oauth]\nenabled = false");
        assert!(!off.oauth.enabled, "an explicit enabled = false wins");

        let own = with_domain("[oauth]\npublic_url = \"https://gw.example.org\"");
        assert_eq!(
            own.oauth.public_url.as_deref(),
            Some("https://gw.example.org")
        );
    }

    #[test]
    fn no_domain_changes_nothing() {
        let mut config: AmoebaConfig = toml::from_str(&local_jwt_toml("")).unwrap();
        config.apply_domain(false);
        assert!(config.server.tls.is_none());
        assert!(!config.oauth.enabled);
        assert!(config.oauth.public_url.is_none());
    }

    #[test]
    fn domains_must_be_plain_dns_names() {
        for bad in [
            "https://mcp.example.com",
            "mcp.example.com:443",
            "localhost",
            "10.0.0.1",
            "mcp.example.com/x",
            "-a.example.com",
        ] {
            let tls = TlsSettings::for_domain(bad, None);
            assert!(tls.validate().is_err(), "{bad} should be refused");
        }
        assert!(
            TlsSettings::for_domain("MCP.Example.com ", None)
                .validate()
                .is_ok()
        );
        assert!(
            TlsSettings::for_domain("mcp.example.com", Some("not an email".into()))
                .validate()
                .is_err()
        );
    }

    #[test]
    fn tls_settings_come_from_the_environment() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert!(TlsSettings::from_env(env(&[])).is_none());
        assert!(TlsSettings::from_env(env(&[("AMOEBA_DOMAIN", " ")])).is_none());
        let tls = TlsSettings::from_env(env(&[
            ("AMOEBA_DOMAIN", "mcp.example.com"),
            ("AMOEBA_ACME_EMAIL", "ops@example.com"),
            ("AMOEBA_ACME_STAGING", "1"),
            ("AMOEBA_HTTP_REDIRECT_BIND", ""),
        ]))
        .unwrap();
        assert_eq!(tls.domain, "mcp.example.com");
        assert_eq!(tls.acme_email.as_deref(), Some("ops@example.com"));
        assert!(tls.staging);
        assert_eq!(tls.http_redirect_bind_addr, "");
        tls.validate().unwrap();
    }

    // @lat: [[gateway#Metrics#Off unless configured]]
    #[test]
    fn metrics_are_off_unless_configured_and_never_share_the_api_listener() {
        let parse = |extra: &str| toml::from_str::<AmoebaConfig>(&local_jwt_toml(extra)).unwrap();
        assert_eq!(parse("").metrics, None);

        let on = parse("[metrics]\n");
        assert_eq!(
            on.metrics.as_ref().unwrap().bind_addr,
            DEFAULT_METRICS_BIND_ADDR
        );
        on.validate().unwrap();

        let same = parse("[metrics]\nbind_addr = \"127.0.0.1:9090\"\n");
        assert!(same.validate().unwrap_err().contains("listener of its own"));
        let short = parse("[metrics]\nbearer_token = \"short\"\n");
        assert!(short.validate().unwrap_err().contains("bearer_token"));
        assert!(
            toml::from_str::<AmoebaConfig>(&local_jwt_toml("[metrics]\nport = 1\n")).is_err(),
            "unknown keys are refused"
        );

        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(MetricsSettings::from_env(env(&[])), None);
        assert_eq!(
            MetricsSettings::from_env(env(&[
                ("AMOEBA_METRICS_BIND_ADDR", "0.0.0.0:9464"),
                ("AMOEBA_METRICS_BEARER_TOKEN", "0123456789abcdef"),
            ])),
            Some(MetricsSettings {
                bind_addr: "0.0.0.0:9464".into(),
                bearer_token: Some("0123456789abcdef".into()),
            })
        );
    }

    // @lat: [[gateway#Metrics#An open listener needs a token]]
    #[test]
    fn metrics_beyond_loopback_need_a_bearer_token() {
        let check = |addr: &str, token: Option<&str>| {
            MetricsSettings {
                bind_addr: addr.into(),
                bearer_token: token.map(str::to_string),
            }
            .validate("0.0.0.0:9090")
        };
        for open in ["0.0.0.0:9464", "[::]:9464", "192.0.2.10:9464"] {
            let refused = check(open, None).unwrap_err();
            assert!(refused.contains("bearer_token"), "{open}: {refused}");
            check(open, Some("0123456789abcdef")).unwrap();
        }
        for local in ["127.0.0.1:9464", "127.0.0.2:9464", "[::1]:9464"] {
            check(local, None).unwrap();
        }
    }
}
