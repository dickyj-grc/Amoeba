//! An OpenID Connect relying party for one identity provider: discovery,
//! its signing keys, ID token checks, and the code and refresh grants.
//!
//! Used for "Sign in with Google, Microsoft or Keycloak"
//! ([`crate::auth::providers`]), for ID-JAG assertions
//! ([`crate::oauth::id_jag`]), and to find the JWKS in JWKS mode.

use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;
use serde_json::Value;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, OnceCell, RwLock};

/// Asymmetric algorithms only: an IdP's keys are public.
pub const ALGORITHMS: &[Algorithm] = &[
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];
/// An unknown `kid` refetches the keys at most this often, so key rotation
/// works and a flood of bogus tokens cannot hammer the IdP.
const KEY_REFETCH_INTERVAL: Duration = Duration::from_secs(60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// The parts of `/.well-known/openid-configuration` Amoeba uses.
#[derive(Debug, Clone, Deserialize)]
pub struct Discovery {
    pub issuer: String,
    #[serde(default)]
    pub authorization_endpoint: Option<String>,
    #[serde(default)]
    pub token_endpoint: Option<String>,
    pub jwks_uri: String,
    #[serde(default)]
    pub token_endpoint_auth_methods_supported: Vec<String>,
}

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(HTTP_TIMEOUT)
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default()
}

/// Fetches the issuer's discovery document; its `issuer` must match.
pub async fn discover(http: &reqwest::Client, issuer: &str) -> Result<Discovery, String> {
    let url = format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    );
    let response = http
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("cannot reach {url}: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("{url} answered {}", response.status()));
    }
    let doc: Discovery = response
        .json()
        .await
        .map_err(|e| format!("{url} is not an OpenID configuration: {e}"))?;
    if doc.issuer.trim_end_matches('/') != issuer.trim_end_matches('/') {
        return Err(format!(
            "{url} names issuer {} instead of {issuer}",
            doc.issuer
        ));
    }
    Ok(doc)
}

/// An IdP's signing keys, refetched when a token names a key not seen yet.
pub struct KeyCache {
    url: String,
    keys: RwLock<JwkSet>,
    last_fetch: Mutex<Option<Instant>>,
}

impl KeyCache {
    pub fn new(url: String) -> Self {
        Self {
            url,
            keys: RwLock::new(JwkSet { keys: Vec::new() }),
            last_fetch: Mutex::new(None),
        }
    }

    async fn refetch(&self, http: &reqwest::Client) -> Result<(), String> {
        let mut last = self.last_fetch.lock().await;
        if last.is_some_and(|t| t.elapsed() < KEY_REFETCH_INTERVAL) {
            return Ok(());
        }
        *last = Some(Instant::now());
        let set = http
            .get(&self.url)
            .send()
            .await
            .map_err(|e| format!("cannot fetch keys from {}: {e}", self.url))?
            .json::<JwkSet>()
            .await
            .map_err(|e| format!("{} is not a JWKS: {e}", self.url))?;
        *self.keys.write().await = set;
        Ok(())
    }

    async fn key(
        &self,
        http: &reqwest::Client,
        kid: Option<&str>,
    ) -> Result<jsonwebtoken::jwk::Jwk, String> {
        let find = |set: &JwkSet| match kid {
            Some(kid) => set.find(kid).cloned(),
            // A token without `kid` only works when the IdP has one key.
            None => (set.keys.len() == 1).then(|| set.keys[0].clone()),
        };
        if let Some(jwk) = find(&*self.keys.read().await) {
            return Ok(jwk);
        }
        self.refetch(http).await?;
        find(&*self.keys.read().await).ok_or_else(|| "the token's signing key is unknown".into())
    }
}

/// What a JWT from an IdP must satisfy beyond its signature.
pub struct Expect<'a> {
    pub issuer: &'a str,
    /// Any one of these must be in `aud`.
    pub audience: &'a [String],
    /// The `typ` header, when the token type requires one (ID-JAG).
    pub typ: Option<&'a str>,
}

/// Checks a JWT's signature against `keys`, its issuer, audience and
/// expiry, and returns its claims.
pub async fn verify_jwt(
    http: &reqwest::Client,
    keys: &KeyCache,
    token: &str,
    expect: &Expect<'_>,
) -> Result<Value, String> {
    let header = decode_header(token).map_err(|e| format!("not a JWT: {e}"))?;
    if !ALGORITHMS.contains(&header.alg) {
        return Err(format!("algorithm {:?} is not accepted", header.alg));
    }
    if let Some(typ) = expect.typ
        && !header
            .typ
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case(typ))
    {
        return Err(format!("token type must be {typ}"));
    }
    let jwk = keys.key(http, header.kid.as_deref()).await?;
    let mut validation = Validation::new(header.alg);
    validation.algorithms = vec![header.alg];
    if let Some(alg) = jwk.common.key_algorithm
        && let Ok(alg) = alg.to_string().parse::<Algorithm>()
        && alg != header.alg
    {
        return Err("the token's algorithm does not match its key".into());
    }
    validation.set_issuer(&[expect.issuer]);
    validation.set_audience(expect.audience);
    validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    validation.leeway = 60;
    let key = DecodingKey::from_jwk(&jwk).map_err(|e| e.to_string())?;
    decode::<Value>(token, &key, &validation)
        .map(|d| d.claims)
        .map_err(|e| format!("token rejected: {e}"))
}

/// A token endpoint's answer.
#[derive(Debug, Deserialize)]
pub struct TokenResponse {
    #[serde(default)]
    pub id_token: Option<String>,
    #[serde(default)]
    pub refresh_token: Option<String>,
}

/// Stands in for the `error` code of a refusal that names none.
pub const NO_ERROR_CODE: &str = "error";

/// Why a token request failed.
#[derive(Debug, PartialEq, Eq)]
pub enum TokenError {
    /// The IdP refused the request, with its `error` code. For a refresh,
    /// `invalid_grant` means the account is disabled, deleted or signed out.
    Refused(String),
    /// The IdP could not be reached or answered with a server error.
    Unavailable(String),
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenError::Refused(e) => write!(f, "refused: {e}"),
            TokenError::Unavailable(e) => write!(f, "unavailable: {e}"),
        }
    }
}

/// A confidential client at one IdP.
pub struct Client {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    discovery: OnceCell<Discovery>,
    keys: OnceCell<KeyCache>,
    pub http: reqwest::Client,
}

impl Client {
    pub fn new(issuer: String, client_id: String, client_secret: String) -> Self {
        Self {
            issuer: issuer.trim_end_matches('/').to_string(),
            client_id,
            client_secret,
            discovery: OnceCell::new(),
            keys: OnceCell::new(),
            http: http_client(),
        }
    }

    /// The discovery document, fetched once (and again after a failure).
    pub async fn discovery(&self) -> Result<&Discovery, String> {
        self.discovery
            .get_or_try_init(|| discover(&self.http, &self.issuer))
            .await
    }

    pub async fn keys(&self) -> Result<&KeyCache, String> {
        let jwks_uri = self.discovery().await?.jwks_uri.clone();
        Ok(self
            .keys
            .get_or_init(|| async { KeyCache::new(jwks_uri) })
            .await)
    }

    /// Verifies a JWT this IdP signed for `audience`.
    pub async fn verify(
        &self,
        token: &str,
        audience: &[String],
        typ: Option<&str>,
    ) -> Result<Value, String> {
        let keys = self.keys().await?;
        verify_jwt(
            &self.http,
            keys,
            token,
            &Expect {
                issuer: &self.issuer,
                audience,
                typ,
            },
        )
        .await
    }

    /// Verifies an ID token issued to this client, and its `nonce` when
    /// one was sent.
    pub async fn verify_id_token(&self, token: &str, nonce: Option<&str>) -> Result<Value, String> {
        let claims = self
            .verify(token, std::slice::from_ref(&self.client_id), None)
            .await?;
        if let Some(nonce) = nonce
            && claims.get("nonce").and_then(Value::as_str) != Some(nonce)
        {
            return Err("the ID token's nonce does not match the sign-in".into());
        }
        Ok(claims)
    }

    async fn token_request(&self, params: &[(&str, &str)]) -> Result<TokenResponse, TokenError> {
        let discovery = self.discovery().await.map_err(TokenError::Unavailable)?;
        let endpoint = discovery
            .token_endpoint
            .as_deref()
            .ok_or_else(|| TokenError::Unavailable("the IdP has no token endpoint".into()))?;
        // client_secret_basic unless the IdP only takes the secret in the body.
        let post_only = !discovery.token_endpoint_auth_methods_supported.is_empty()
            && !discovery
                .token_endpoint_auth_methods_supported
                .iter()
                .any(|m| m == "client_secret_basic");
        let mut form: Vec<(&str, &str)> = params.to_vec();
        let mut request = self.http.post(endpoint);
        if post_only {
            form.push(("client_id", &self.client_id));
            form.push(("client_secret", &self.client_secret));
        } else {
            let enc =
                |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
            request = request.basic_auth(enc(&self.client_id), Some(enc(&self.client_secret)));
        }
        let response = request
            .form(&form)
            .send()
            .await
            .map_err(|e| TokenError::Unavailable(e.to_string()))?;
        let status = response.status();
        if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(TokenError::Unavailable(format!(
                "the IdP answered {status}"
            )));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|e| TokenError::Unavailable(format!("unreadable token response: {e}")))?;
        if !status.is_success() {
            let error = body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or(NO_ERROR_CODE)
                .to_string();
            return Err(TokenError::Refused(error));
        }
        serde_json::from_value(body)
            .map_err(|e| TokenError::Unavailable(format!("unreadable token response: {e}")))
    }

    /// The authorization code grant, with the PKCE verifier.
    pub async fn exchange_code(
        &self,
        code: &str,
        redirect_uri: &str,
        verifier: &str,
    ) -> Result<TokenResponse, TokenError> {
        self.token_request(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", verifier),
        ])
        .await
    }

    /// The refresh grant: succeeds only while the account is still active.
    pub async fn refresh(&self, refresh_token: &str) -> Result<TokenResponse, TokenError> {
        self.token_request(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ])
        .await
    }
}
