---
lat:
  require-code-mention: true
---
# Users

In local JWT mode, admins manage who can sign in (to the console and, through OAuth, from AI apps) on the console's Users page, backed by `/admin/users`.

The handlers live in [[src/routing/admin.rs]]; `users.json` keeps Argon2 hashes ([[src/auth/users.rs#UserStore]]). Writes are serialized so two admins saving at once cannot overwrite each other. `amoeba-admin` stays for recovery from the server. With `auth.mode = "jwks"` users belong to the identity provider: the list says so and changes answer 409.

## Listing

`GET /admin/users` returns each user's name, roles, org, admin flag, what they can reach and connected app count, never a password hash; non-admins get 403.

[[src/routing/admin.rs#list_users]] also returns `known_roles`, the roles services grant plus `admin` ([[src/routing/admin.rs#known_roles]]). Users' own roles are left out, so a typo someone holds is flagged in the console instead of suggested.

## Can reach

For each user the gateway lists the services their roles unlock, with the operations and, for MCP apps, the approved tools they may call, by the proxy's own checks.

[[src/routing/admin.rs#reach]] uses [[src/routing/operation.rs#authorize]] and [[src/apps/hub.rs#may_call]], so it matches what a request would get and starts no app. Public services are left out.

## Safety rules

Rules that keep the gateway usable are enforced by the gateway, not only by the console, so a script or an AI agent with an admin token gets the same answers.

### The last admin stays

Deleting the last admin, or removing their admin role, answers 409.

### No self-lockout

An admin cannot delete themselves or remove their own admin role (409); changing their own password is allowed.

### Input checks

Passwords need at least 8 characters; usernames are 1–64 letters, digits, `.`, `_`, `-` or `@`; roles are trimmed and de-duplicated and may not contain commas or spaces, since apps receive them comma-separated in `x-amoeba-roles`.

### Changes reach connected apps

A new password ends the user's OAuth connections at once; new roles end their current access tokens but keep the connections, so the next refresh carries the new roles.

[[src/state.rs#AppState#revoke_oauth_for_user]] and [[src/state.rs#AppState#revoke_oauth_access_tokens_for_user]]. Console sign-in tokens keep their old roles until they expire (one hour by default); personal tokens end at once ([[gateway#Personal tokens#List and revoke]]).

## Identity providers

Real company IdPs (Entra, Keycloak, Okta, Google) work two ways: as the token issuer in JWKS mode, or as "Sign in with ..." buttons in local JWT mode that create users on first sign-in.

A preset ([[src/auth/claims_map.rs#Preset]]) knows where each IdP keeps the user id, name, roles and org; `[auth.claims]` (JWKS mode) or a provider's `claims` overrides any of it, including a `role_map` from IdP roles or groups to Amoeba roles. [[src/auth/claims_map.rs#ClaimMapping]] does the reading. `GET /auth/me` ([[src/routing/sign_in.rs#me]]) shows what Amoeba read from the caller's token, to check a mapping.

### Claim presets

Entra reads `oid`, app `roles` and tenant `tid`; Keycloak reads realm and client roles; Okta reads `uid` and `groups`; Google has no roles. A token without `jti` gets one from its hash, so it can still be revoked.

Before, JWKS mode decoded tokens straight into `Claims`, which needed a top-level `roles` array and a `jti`, so real Entra, Keycloak and Okta tokens got 401. A `role_map`, when set, keeps only mapped values, so an IdP group literally named `admin` does not become Amoeba's `admin`.

### JWKS mode checks issuer and audience

`auth.issuer` and `auth.audience` are required in JWKS mode, so a token the IdP signed for another app, or another issuer's token, is refused; `jwks_url` may be left out and comes from the issuer's discovery document.

### Real IdP tokens are accepted

Entra-, Keycloak- and Okta-shaped tokens signed by the IdP's key pass in JWKS mode with their roles mapped, and `/auth/me` shows the result; a wrong audience or issuer gets 401.

### Provider settings are checked

`[[auth.providers]]` needs local JWT mode, an issuer (Google's is built in), a client secret for sign-in, and `oauth.public_url` for the callback. A Google provider needs `allowed_domains` or `allow_any_account`, since anyone has a Google account.

### Sign-in creates the user

`/auth/oidc/<id>/start` sends the browser to the IdP with PKCE, `state` and `nonce`; the callback checks the ID token and creates the user on first sign-in, linked to the IdP account and without a password.

[[src/auth/providers.rs#Providers]] keeps sign-ins in flight for 10 minutes; [[src/auth/providers.rs#provision]] creates or finds the user. Roles in the ID token replace the stored ones at each sign-in; without any, a new user gets `claims.default_roles` and admins set roles in the console. The console gets its token in the URL fragment (`/#amoeba_token=`), which never reaches a server log. The OAuth consent page offers the same buttons, so ChatGPT and Claude connections can use the IdP too.

### Sign-in never takes over a local user

When a user of the IdP's name already exists and is not linked to that IdP account, sign-in is refused instead of signing in as them.

### Disabled in the IdP ends connections

Before refreshing an AI app connection of an IdP user, Amoeba refreshes that user's IdP token; a refusal (disabled, deleted, signed out) ends the connection and its access tokens.

The IdP's refresh token is kept in `idp_sessions.json` ([[src/auth/idp_sessions.rs#IdpSessions]], owner-only). The check runs before Amoeba's own refresh token is used up ([[src/oauth/grants.rs#GrantStore#peek]]), so an IdP outage answers 503 `temporarily_unavailable` and the app retries with the same token. A good answer is reused for 60 seconds. Personal tokens of a disabled user still last until they expire or an admin deletes the user.
