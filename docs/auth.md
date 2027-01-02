---
title: Sign-in, tokens and users
description: Local JWT and JWKS modes, the built-in OAuth server for ChatGPT and Claude, users.json, amoeba-admin, the users API, login and revocation.
---

# Sign-in, tokens and users

## Dual Auth Mode: Local vs. Amoeba Identity Provider

The orchestrator abstracts token verification into a single `JwtEngine`. The engine operates either in **Offline/Local Mode** or **Cloud/Amoeba OIDC Mode** based on `/etc/amoeba/config.toml`.

```toml
# /etc/amoeba/config.toml

[server]
bind_addr = "127.0.0.1:8080"
mode = "standalone"

[auth]
# Modes: "local_jwt" or "jwks"
mode = "jwks"
issuer = "https://auth.amoeba.com"
jwks_url = "https://auth.amoeba.com/.well-known/jwks.json"
audience = "amoeba-compute"

# Required only if mode = "local_jwt"
jwt_secret = "env:AMOEBA_LOCAL_JWT_SECRET"
users_file = "/etc/amoeba/users.json"
revocation_file = "/etc/amoeba/revoked_tokens.json"

```

The server reads this file from `$AMOEBA_CONFIG` (default `/etc/amoeba/config.toml`) once at startup. Startup fails closed: if `auth.jwt_secret = "env:VAR_NAME"` references an unset variable (or the config file is absent and `AMOEBA_LOCAL_JWT_SECRET` is unset), the process exits with an error rather than falling back to a known default secret. It also refuses a secret under 32 bytes and the placeholder of older `.env.example` files; make one with `openssl rand -hex 32`. If no config file exists at all, Amoeba falls back to legacy environment-based configuration (`local_jwt` mode, fixed paths, `0.0.0.0:8080`).

---

### Authentication Sequence Comparison

```
┌────────────────────────────────────────────────────────────────────────────────────────┐
│ MODE A: LOCAL JWT MODE (Standalone / Offline)                                          │
│                                                                                        │
│ [ Client ] ──( 1. POST /auth/login )──► [ Axum Engine ] ──( 2. Verifies Argon2 Hash ) │
│                                                │                                       │
│                                       3. Issues Local HMAC JWT                         │
│                                                │                                       │
│ [ Client ] ◄───────────────────────────────────┘                                       │
│                                                                                        │
│ [ Client ] ──( 4. GET /v1/gemma4 + Bearer JWT )──► [ Axum Engine ]                     │
│                                                         │                              │
│                                                5. Decodes with local secret            │
└────────────────────────────────────────────────────────────────────────────────────────┘

┌────────────────────────────────────────────────────────────────────────────────────────┐
│ MODE B: Amoeba JWKS MODE (Distributed / Multi-Tenant)                                │
│                                                                                        │
│ [ Background Task ] ──( Periodically Syncs )──► [ Amoeba IdP (/.well-known/jwks) ]   │
│         │                                                                              │
│         ▼                                                                              │
│ [ Local JWKS Cache ]                                                                   │
│         ▲                                                                              │
│         │                                                                              │
│ [ Client ] ──( 1. GET /v1/gemma4 + Amoeba Signed JWT )──► [ Axum Engine ]          │
│                                                                    │                   │
│                                                      2. Validates via cached public key│
└────────────────────────────────────────────────────────────────────────────────────────┘

```

---

### Rust Unified Verification Engine Implementation

```rust
use axum::{
    extract::{Request, State},
    http::{header::AUTHORIZATION, StatusCode},
    middleware::Next,
    response::Response,
};
use jsonwebtoken::{decode, decode_header, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Claims {
    pub sub: String,
    pub org_id: Option<String>,
    pub roles: Vec<String>,
    pub exp: usize,
}

#[derive(Clone)]
pub enum AuthMode {
    LocalJwt {
        secret: Vec<u8>,
    },
    Jwks {
        jwks_url: String,
        cached_keys: Arc<RwLock<jsonwebtoken::jwk::JwkSet>>,
    },
}

pub struct JwtEngine {
    pub mode: AuthMode,
    pub validation: Validation,
}

impl JwtEngine {
    pub async fn verify_token(&self, token: &str) -> Result<Claims, String> {
        match &self.mode {
            AuthMode::LocalJwt { secret } => {
                let key = DecodingKey::from_secret(secret);
                decode::<Claims>(token, &key, &self.validation)
                    .map(|d| d.claims)
                    .map_err(|e| format!("Local HMAC failed: {}", e))
            }
            AuthMode::Jwks { cached_keys, .. } => {
                let header = decode_header(token).map_err(|e| e.to_string())?;
                let kid = header.kid.ok_or("Token missing 'kid' header")?;

                let keys = cached_keys.read().await;
                let jwk = keys.find(&kid).ok_or("Key ID not found in JWKS cache")?;

                let decoding_key = DecodingKey::from_jwk(jwk).map_err(|e| e.to_string())?;
                decode::<Claims>(token, &decoding_key, &self.validation)
                    .map(|d| d.claims)
                    .map_err(|e| format!("Amoeba JWKS validation failed: {}", e))
            }
        }
    }
}

// Unified Middleware Function
pub async fn unified_auth_middleware(
    State(engine): State<Arc<JwtEngine>>,
    mut req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let auth_header = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?;

    if !auth_header.starts_with("Bearer ") {
        return Err(StatusCode::UNAUTHORIZED);
    }

    let token = &auth_header[7..];

    match engine.verify_token(token).await {
        Ok(claims) => {
            req.extensions_mut().insert(claims);
            Ok(next.run(req).await)
        }
        Err(err) => {
            tracing::error!("Authentication failure: {}", err);
            Err(StatusCode::UNAUTHORIZED)
        }
    }
}

```

---

### One-URL sign-in for ChatGPT and Claude (built-in OAuth server)

Without an identity team, you don't need Keycloak or Auth0 for this. Turn on Amoeba's own OAuth 2.1 server in `config.toml`:

```toml
[oauth]
enabled = true
public_url = "https://gw.example.com"
```

Then add `https://gw.example.com/v1/finance-db/mcp` as a connector in ChatGPT (developer mode) or Claude. The app finds Amoeba from the 401, sends the person to Amoeba's consent page ("Claude wants to use finance-db as you"), and gets a token that works on that one service only. Roles and `tool:<name>` permissions still decide which tools it may call.

- Clients identify themselves with a Client ID Metadata Document; by default only OpenAI's and Anthropic's domains are accepted (`allowed_client_hosts`, or `allow_any_client = true`). Fetches are SSRF-guarded.
- PKCE `S256` is required; codes last 60 s and work once; refresh tokens rotate, and reusing one revokes the whole connection.
- The console's **Connected apps** dialog lists every connection per user with a Revoke button; deleting a user ends theirs.
- Dynamic Client Registration (`dynamic_client_registration = true`) is off by default. Local apps whose callbacks are all on `localhost` or `127.0.0.1`, such as Gemini CLI, may still register (`loopback_client_registration = false` stops that), and a loopback callback may use any port (RFC 8252).

Without a config file, `AMOEBA_OAUTH_PUBLIC_URL=https://gw.example.com` turns it on with the defaults.

## User Access Management (Local JWT Mode)

When `auth.mode = "local_jwt"`, users live in `/etc/amoeba/users.json` — username, Argon2id password hash, roles, and org. There are two ways to manage that file, and they're deliberately gated differently.

### `users.json` Schema

```json
{
  "users": {
    "dicky": {
      "password_hash": "$argon2id$v=19$m=65536,t=3,p=4$c29tZXNhbHRzdHJpbmc$9x2aX5q2K8mQp1vT6y8uZ1wA7sK4jL3mP0nO9rS8tU",
      "roles": ["admin", "analyst"],
      "org_id": "org_amoeba_hq"
    },
    "analyst_user": {
      "password_hash": "$argon2id$v=19$m=65536,t=3,p=4$YW5vdGhlcnNhbHQ$2y8uZ1wA7sK4jL3mP0nO9rS8tU9x2aX5q2K8mQp1vT6",
      "roles": ["analyst"],
      "org_id": "org_client_alpha"
    },
    "viewer_bot": {
      "password_hash": "$argon2id$v=19$m=65536,t=3,p=4$Ym90c2FsdHN0cmluZw$7sK4jL3mP0nO9rS8tU9x2aX5q2K8mQp1vT62y8uZ1wA",
      "roles": ["viewer"],
      "org_id": "org_client_alpha"
    }
  }
}
```

`password_hash` is never a plaintext password — it's generated by hashing with Argon2id and a random salt (see 6.2/6.3 below). Never hand-write this field.

### Bootstrap: the `amoeba-admin` CLI

There's a bootstrapping problem with managing users purely over HTTP: you can't get an admin-scoped JWT before an admin user exists. `amoeba-admin` is the local, on-box tool that breaks that cycle — run it once to seed the first admin, then manage everyone else through the API (6.3).

```bash
# Create the first admin user
amoeba-admin add-user dicky hunter2 --roles admin,analyst --org org_amoeba_hq

# Change a password and/or roles
amoeba-admin update-user dicky --password new-password --roles admin

# Remove a user
amoeba-admin delete-user analyst_user

# Point at a non-default file (defaults to /etc/amoeba/users.json)
amoeba-admin add-user viewer_bot secret --roles viewer --org org_client_alpha --users-file ./config/users.json
```

With `amoeba-admin`, deleting a user or giving them a new password or other roles ends their sign-ins, personal tokens and AI app connections. A running gateway notices within seconds; no restart is needed. Someone new with the same name does not get them back.

**After upgrading from 0.2.3 or earlier:** what users deleted or changed with `amoeba-admin` before the upgrade held is not ended by it. As an admin, list everyone's personal tokens with `GET /auth/mcp-tokens?all=true` and connections with `GET /admin/oauth/connections`, and end theirs with `DELETE /auth/mcp-tokens/<jti>` and `DELETE /admin/oauth/connections/<id>`.

Each command loads `users.json`, applies the change, and rewrites the file with `0600` permissions (owner read/write only) — the file holds password hashes, so it's never left world-readable. It takes the same lock as the gateway, so it is safe to run while the gateway is up; if the lock stays taken for 5 seconds, the command fails and changes nothing. In the Docker Compose deployment, run this via `docker compose exec orchestrator amoeba-admin ...` against the mounted `/etc/amoeba/users.json`.

### `/admin/users` HTTP API

Once at least one admin exists, everyone else can be managed over HTTP instead of shelling into the box. These routes require the **same JWT verification as every other endpoint, plus `"admin"` in the caller's `roles`** — there's no separate secret to provision or rotate.

| Method | Path | Body | Result |
| --- | --- | --- | --- |
| `GET` | `/admin/users` | — | `200` with every user (never a password hash), what each can reach, and known roles |
| `POST` | `/admin/users` | `{"username", "password", "roles", "org_id"}` | `201 Created`, `409 Conflict` if the username exists, `400` for a weak password (under 8 characters), bad username or a role with a comma |
| `PATCH` | `/admin/users/:username` | any of `{"password", "roles", "org_id"}` | `200 OK`, `404` if unknown, `400` if body is empty, `409` if it would remove the last admin or your own admin role |
| `DELETE` | `/admin/users/:username` | — | `204 No Content`, `404` if unknown, `409` for yourself or the last admin |
| `POST` | `/admin/users/:username/disable` | — | `200` with what was revoked: no sign-in, and every token they hold is refused. `404` if unknown, `409` for yourself or the last admin, `500` with `"saved": false` if it holds only until a restart: retry |
| `POST` | `/admin/users/:username/enable` | — | `200`: they can sign in again, but no token from before works. `404` if unknown |

The web console's **Users** page uses these routes. A new password ends the user's sign-ins, personal tokens and connected AI apps (OAuth). New roles end their sign-ins and personal tokens; connected AI apps stay and get the new roles at their next refresh. Changing your own password signs you out too. With `auth.mode = "jwks"` users are managed in your identity provider and these routes answer `409`.

People who sign in with an `[[auth.providers]]` entry are disabled by Amoeba when that provider refuses them; it asks every `[auth] leaver_check_minutes` (15). Such a disable ends when they sign in with it again, an admin's only with `/enable`. The page does not show who is disabled yet; `GET /admin/users` does. Before going back to a version without these routes, see "Before a rollback" in `lat.md/users.md`.

```bash
curl -X POST https://compute.yourdomain.com/admin/users \
  -H "Authorization: Bearer $ADMIN_JWT" \
  -H "Content-Type: application/json" \
  -d '{"username": "new_analyst", "password": "a-long-password", "roles": ["analyst"], "org_id": "org_client_alpha"}'
```

A request without a valid token gets `401`; a valid token without the `admin` role gets `403` — the same per-service pattern used for proxied requests (section 4), just with a fixed required role instead of a per-service permission map.

### Obtaining a Token: `POST /auth/login`

In local JWT mode, call the public login endpoint with a username and password from `users.json`:

```bash
curl -X POST https://compute.yourdomain.com/auth/login \
  -H "Content-Type: application/json" \
  -d '{"username": "dicky", "password": "hunter2"}'
```

On success it returns a short-lived JWT:

```json
{
  "token": "eyJhbG...",
  "expires_at": 1722070800
}
```

Use the token as `Authorization: Bearer <token>` for subsequent API calls. Token lifetime defaults to 1 hour and can be changed with `AMOEBA_TOKEN_TTL_SECONDS`.

### Revoking a Token: `POST /auth/revoke`

An admin can revoke their own current token (or any token they hold) before it naturally expires:

```bash
curl -X POST https://compute.yourdomain.com/auth/revoke \
  -H "Authorization: Bearer $TOKEN"
```

Revocations are persisted to `revocation_file` (default `/etc/amoeba/revoked_tokens.json`, settable in `config.toml`) and survive process restarts: a revoked token stays rejected until it naturally expires, even if the server restarts with the same signing secret. Unrevoked tokens remain valid across a restart.

### Choosing Between User Management Paths

- **CLI**: local/break-glass only. Whoever can shell into the host and write `/etc/amoeba/users.json` can run it — there's no additional app-level auth on top, so restrict host/SSH access accordingly.
- **API**: the ongoing, day-to-day path. Every action is tied to a real `sub` in an admin's JWT, giving you an audit trail the CLI doesn't. Consider binding `/admin/*` to an internal-only network or loopback port in front-line deployments, as defense in depth beyond the role check.
