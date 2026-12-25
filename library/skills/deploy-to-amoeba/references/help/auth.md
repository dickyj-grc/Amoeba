# Amoeba Authentication

Amoeba uses JWT-based authentication with two modes:

## Local JWT mode (default)
- Users are managed via `/admin/users` API (create/update/delete).
- Tokens are obtained via `POST /auth/login` with username/password.
- Tokens include roles and optional org_id for multi-tenancy.

## JWKS mode
- Amoeba validates tokens against a remote JWKS endpoint.
- Useful for integrating with corporate identity providers (Okta, Auth0, etc.).

## Token format
- All requests to non-public services need `Authorization: Bearer <token>`.
- The proxy validates the token, checks permissions, and forwards the request.
- Upstream services never see the JWT (unless upstream_auth is configured).
