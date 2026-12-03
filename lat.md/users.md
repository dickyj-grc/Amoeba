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
