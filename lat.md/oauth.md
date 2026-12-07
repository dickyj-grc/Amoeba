---
lat:
  require-code-mention: true
---
# OAuth

Amoeba can be its own OAuth 2.1 authorization server, so a person adds one service URL to ChatGPT or Claude, signs in on Amoeba's consent page, and the app gets a token for that one service.

The server lives in [[src/oauth/mod.rs#OAuthServer]] and its endpoints in [[src/routing/oauth.rs]]. It is off by default: `[oauth] enabled = true` plus a fixed `public_url` in `config.toml` (or `AMOEBA_OAUTH_PUBLIC_URL` without a config file), local JWT mode only. In JWKS mode Amoeba keeps pointing discovery at the outside identity provider.

`public_url` is used for redirects, the issuer and token audiences instead of `X-Forwarded-Host`: on an authorization endpoint, whoever can set that header could change where people are sent.

## Discovery

A client finds the server from a 401: the protected resource metadata lists `public_url` as the authorization server, and `/.well-known/oauth-authorization-server` (RFC 8414) lists the endpoints.

[[src/routing/oauth.rs#metadata]] advertises `S256` as the only PKCE method, `none` as the only client authentication (public clients), the single `mcp` scope, client ID metadata documents, and `iss` on the redirect. `registration_endpoint` appears only when registration is on. The protected resource metadata uses `public_url` and adds `scopes_supported` ([[src/routing/resource_metadata.rs#metadata]]).

## Sign-in and consent

`GET /oauth/authorize` checks the request and shows one small server-rendered page: which app, which service, which tools, and a username and password form.

[[src/routing/oauth.rs#authorize]] resolves the client, requires an exact `redirect_uri` match (only a loopback redirect's port may differ), `response_type=code`, an `S256` challenge, and a `resource` naming a non-public service on this gateway. The page has a strict CSP, `X-Frame-Options: DENY` and no scripts. [[src/routing/oauth.rs#authorize_submit]] re-runs every check, applies the same failed sign-in limits as `/auth/login`, and on approval redirects with a one-time code, `state` and `iss`. Deny redirects with `access_denied`.

It is rendered by the gateway, not the React console, so it works when the console is not shipped and the page that takes a password stays tiny.

### Unregistered redirects are refused

A client or redirect URI that cannot be verified gets an error page, never a redirect, so the endpoint cannot bounce people to an attacker's address.

## Tokens

`POST /oauth/token` swaps a code (with its PKCE verifier) or a refresh token for a one-hour access token and a new refresh token.

Codes live in memory for 60 seconds and are tied to the user, client, redirect URI, challenge and resource ([[src/oauth/codes.rs#CodeStore]]). Access tokens are HMAC JWTs with `kid` `amoeba-oauth`, signed with a key derived from the gateway secret ([[src/oauth/mod.rs#access_token_key]]), so they never pass as console tokens. Roles are read from the users file at each issue, so a role change applies at the next refresh.

### Codes are single use and need PKCE

A code works once; a wrong verifier, client or redirect URI fails and still burns the code.

### One service per token

The access token's `aud` is `<public_url>/v1/<service>/`; the proxy answers 401 `invalid_token` for it on any other service, and the admin API refuses it.

[[src/oauth/mod.rs#verify_access_token]] sets `resource` on the claims, [[src/routing/proxy.rs#audience_matches]] compares it with the service, and [[src/auth/middleware.rs#unified_auth_middleware]] rejects any token that has one. Roles and `tool:<name>` permissions still decide what the user may call.

## Refresh tokens

Each approval is a grant whose refresh token rotates on every use; only SHA-256 hashes are stored, in `oauth_grants.json` next to the catalog.

[[src/oauth/grants.rs#GrantStore]] keeps the current hash, recent used hashes and the access tokens issued, and slides the expiry (`refresh_token_ttl_days`, 30 by default) on each rotation.

### Reuse revokes the grant

A refresh token presented a second time means it was copied: the grant is deleted and its unexpired access tokens go on the revocation list.

## Clients

A client is identified by a Client ID Metadata Document, an HTTPS URL serving JSON with its name and redirect URIs; Dynamic Client Registration is for local apps without one, and for older clients when turned on.

[[src/oauth/clients.rs#ClientRegistry]] caches documents for three hours. The document's `client_id` must equal its URL, and the URL must have a path.

### Metadata URLs are guarded

The client chooses the URL, so it is fetched only through the URL guard and, unless `allow_any_client` is set, only from `allowed_client_hosts` (OpenAI's and Anthropic's domains by default).

### Dynamic registration is opt-in

Registering a client with an HTTPS redirect needs `dynamic_client_registration = true`; without it only loopback apps may register, and with `loopback_client_registration = false` too `POST /oauth/register` is gone.

Registration takes public clients only and is rate limited per address. A client registered under full registration stops resolving once the flag is off.

### Loopback apps register by default

A client whose every redirect URI is `http://localhost`, `127.0.0.1` or `[::1]` may register without the flag, so Gemini CLI, which has no client metadata document, can sign in.

Gemini CLI reads `registration_endpoint` from the metadata and stops with "No client ID provided and dynamic registration not supported" without one; it registers `http://localhost:<OS port>/oauth/callback` at every sign-in. Such a client's codes can only reach the signing-in person's machine, and the consent page calls it an unverified app on your computer, since it named itself. `loopback_client_registration = false` turns it off. When the 500-client cap is reached, an old loopback registration makes room; refresh tokens do not need the registration.

### Loopback redirects may use any port

A redirect to `http://127.0.0.1`, `[::1]` or `localhost` matches a registered one with any port, as RFC 8252 section 7.3 requires; path, query and host still match exactly.

Claude Code's and Codex's client metadata documents list `http://localhost/callback` and `http://127.0.0.1/callback` without a port and add the one their listener got. [[src/oauth/clients.rs#Client#allows_redirect]] applies the rule.

## ID-JAG

With an ID-JAG (Identity Assertion JWT Authorization Grant), an admin allows an AI app once in the company IdP and people use it with no consent screen; `/oauth/token` takes `grant_type=urn:ietf:params:oauth:grant-type:jwt-bearer`.

This is MCP's Enterprise-Managed Authorization, e.g. Claude Enterprise with Okta. The app swaps the person's SSO session at the IdP for an ID-JAG naming Amoeba's issuer, then posts it here. An `[[auth.providers]]` entry whose `id_jag_clients` lists the app makes its issuer trusted ([[src/oauth/id_jag.rs#verify]]). The user is created on first use like a sign-in, and the token is for the assertion's `resource` (else the request's, else the tool hub). No refresh token is issued: the app asks the IdP again, which refuses disabled people. Each use is listed under Connected apps while its token lasts. Metadata lists the grant type only when an IdP is trusted for it.

### Assertions are checked

An assertion needs the IdP's signature, `typ` `oauth-id-jag+jwt`, `aud` = Amoeba's issuer, a listed `client_id` matching the request's, a lifetime of at most 10 minutes, and a `jti` not used before.

## Connected apps

Admins see every connection per user in the console's Connected apps dialog and can revoke one; deleting a user ends all of theirs at once.

`GET /admin/oauth/connections[?user=]` and `DELETE /admin/oauth/connections/<id>` ([[src/routing/oauth.rs#list_connections]], [[src/routing/oauth.rs#revoke_connection]]). [[src/routing/admin.rs#delete_user]] calls [[src/state.rs#AppState#revoke_oauth_for_user]], and a refresh for a user who no longer exists fails and drops the grant.
