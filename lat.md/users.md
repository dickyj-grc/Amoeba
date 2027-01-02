---
lat:
  require-code-mention: true
---
# Users

In local JWT mode, admins manage who can sign in (to the console and, through OAuth, from AI apps) on the console's Users page, backed by `/admin/users`.

The handlers live in [[src/routing/admin.rs]]; `users.json` keeps Argon2 hashes ([[src/auth/users.rs#UserStore]]). Writes are serialized, also with `amoeba-admin`, so two admins saving at once cannot overwrite each other ([[users#Changes from two processes]]). `amoeba-admin` stays for recovery from the server. With `auth.mode = "jwks"` users belong to the identity provider: the list says so and changes answer 409.

## Listing

`GET /admin/users` returns each user's name, roles, org, admin flag, what they can reach and connected app count, never a password hash; non-admins get 403.

[[src/routing/admin.rs#list_users]] also returns `known_roles`, the roles services grant plus `admin` ([[src/routing/admin.rs#known_roles]]). Users' own roles are left out, so a typo someone holds is flagged in the console instead of suggested.

## Can reach

For each user the gateway lists the services their roles unlock, with the operations and, for MCP apps, the approved tools they may call, by the proxy's own checks.

[[src/routing/admin.rs#reach]] uses [[src/routing/operation.rs#authorize]] and [[src/apps/hub.rs#may_call]], so it matches what a request would get and starts no app. Public services are left out.

## Safety rules

Rules that keep the gateway usable are enforced by the gateway, not only by the console, so a script or an AI agent with an admin token gets the same answers.

### The last admin stays

Deleting the last admin, removing their admin role, or disabling them answers 409. A disabled admin does not count ([[src/routing/admin.rs#enabled_admin_count]]).

### No self-lockout

An admin cannot delete, disable, or remove the admin role of themselves (409); changing their own password is allowed.

### Input checks

Passwords need at least 8 characters; usernames are 1–64 letters, digits, `.`, `_`, `-` or `@`; roles are trimmed and de-duplicated and may not contain commas or spaces, since apps receive them comma-separated in `x-amoeba-roles`.

### The CLI checks new usernames

`amoeba-admin add-user` refuses the usernames the admin API refuses ([[src/routing/admin.rs#validate_username]]) and writes nothing. Updating or deleting an existing account does not check its name.

### Changes reach connected apps

A new password ends the user's OAuth connections at once; new roles end their current access tokens but keep the connections, so the next refresh carries the new roles.

[[src/state.rs#AppState#revoke_oauth_for_user]] and [[src/state.rs#AppState#revoke_oauth_access_tokens_for_user]]. Personal tokens end at once ([[gateway#Personal tokens#List and revoke]]).

### Changes end sign-ins

A new password or other roles set in the console end the user's sign-ins at once and after a restart, the changing admin's own included, so a stolen session cannot outlive them.

A password writes `tokens_valid_after`, as on the server. Roles write `sign_ins_valid_after` ([[src/auth/users.rs#User#end_sign_ins]]), which refuses the same tokens but keeps the AI app connections. Signing in again right after waits for the next second ([[src/state.rs#AppState#wait_past_cutoff]]), since a token from the change's own second is refused. A new organization alone ends nothing.

## Disabling a user

`POST /admin/users/<name>/disable` stops a person: no sign-in, no new token, and every token they hold refused from the next request on. `/enable` lets them sign in again.

They go through [[src/state.rs#AppState#disable_user]] and [[src/state.rs#AppState#enable_user]]; people their identity provider no longer accepts are disabled without an admin ([[users#People who left]]). `users.json` records `disabled` (when, why and by whom, [[src/auth/users.rs#Disabled]]) and `tokens_valid_after` ([[src/auth/users.rs#User]]). A disable is logged with the `jti` of every token it revoked, never a token. Disabling revokes the user's OAuth connections and personal tokens by `jti`, as deleting does, and drops their IdP session. Revocation by `jti` alone is not enough: console tokens are not recorded, and the revocation file is best-effort. So [[src/auth/revocation.rs#RevocationStore#check_user]] also refuses by `sub` in [[src/auth/mod.rs#JwtEngine#verify_token]], the one check every request path uses.

Tokens carry `iat` since this change. Older tokens have none: they still work for users never disabled, and are refused for anyone with a cutoff. Service tokens are never refused this way ([[users#Disabling a user#Service tokens are told apart by their mark]]).

Tokens are checked when a request arrives, so a WebSocket already open stays open until either side closes it ([[src/routing/websocket.rs#tunnel]]).

**Before a rollback:** a gateway from before this change ignores who is disabled, and drops it from `users.json` the first time it saves any user. Upgrading again does not bring it back.

Before going back: copy `users.json`, and note who is disabled (`GET /admin/users`). Then, still on this version, delete those users, or give a user with a password a new one. Someone deleted who signs in with an identity provider is created again if that provider still accepts them, so disable them there too. A sign-in token from before the disable works again on the old version until it expires (an hour by default); a new signing secret (`AMOEBA_LOCAL_JWT_SECRET`) ends it at once, with everyone else's tokens.

The older gateway also drops the list of deleted users, so a personal token `amoeba-admin` ended may work again until it expires. Revoke those in the console first, or change the signing secret.

### Every token ends at once

Console, personal (`use`, `deploy`, `admin`), delegated and OAuth tokens of a disabled user are refused; refresh, new personal tokens and IdP sign-in are too. Other users and service tokens keep working.

### Enabling again keeps old tokens dead

Enabling moves the user's cutoff to now and revokes anything issued while they were disabled, so no token from before comes back, legacy ones without `iat` included. A fresh sign-in works.

### Tokens issued while disabled stay dead

A request already past its checks can still finish a personal token or OAuth connection during the disabled time. Enabling revokes them, and the cutoff refuses even a token never recorded; those issued after it work.

### Unredeemed OAuth codes end too

Disabling and enabling both drop the user's OAuth codes waiting to be redeemed ([[src/oauth/codes.rs#CodeStore#revoke_user]]), so a code from before the enable never becomes a connection. Other users' codes stay.

### Older invalid usernames can be disabled

Accounts made before the CLI checked names, with a colon for example, keep working and can be disabled and enabled like any other. Nothing renames or deletes them.

### Service tokens are told apart by their mark

A signed `kind` of `service` marks an app's token; `sub` alone does not, since an older account may be named `mcp:<app>`. An unmarked token is held to the user of that name.

Service tokens from before the mark work unless a user of exactly that name was ever disabled or deleted, or got a new password or roles with `amoeba-admin`; then they, and tokens an app's service token was delegated into, are refused, as they cannot be told from the user's. A new service token works. If `users.json` could not be read at startup, unmarked `mcp:` tokens without `iat` still pass.

### Token age decides after an enable

A token is accepted only if its `iat` is after the cutoff second: one from the same second is refused, since it may predate the change, and the user signs in again. The cutoff never moves back.

### Survives a restart

After a restart the cutoffs come from `users.json`, even if the revocation file was lost. If `users.json` cannot be read at startup, every user token is refused until it is fixed; service tokens still work.

A deleted user stays refused too ([[users#Deleting a user]]).

### A failed save still stops the user

A disable refuses the user's tokens in memory before writing `users.json`; if the write fails it answers 500 with `saved: false` and a retry saves it. An enable writes first: if that fails the user stays disabled.

### The users file is never readable by others

The new content goes into a new file created with mode `0600`, not made private afterwards, so nobody else on the machine can open the password hashes. A file left by a killed save is replaced, never reused.

### A disable during an enable wins

Disables and enables in the gateway run one after the other, each until `users.json` and memory agree. A disable that arrives during an enable takes effect after it, in both places.

### An enable cuts off to the moment it happens

The cutoff is the time the enable gets its turn, not the time it was asked for, so a token signed while it waited stays refused.

### A write cut short keeps the last saved users

`users.json` is replaced by a rename after the new content is fully written ([[src/auth/users.rs#UserStore#save]]). A full disk fails the save, and a restart still finds the last saved users. The file keeps its owner and `0600` mode.

### Admin rules

Only admins with a console or `admin`/`deploy` token may disable or enable; an unknown user answers 404. The last-admin and self-lockout rules apply ([[users#Safety rules]]).

## Deleting a user

Deleting someone, in the console or with `amoeba-admin delete-user`, ends everything they hold: sign-ins, personal and delegated tokens, OAuth connections. It stays so after a restart and when someone new gets the name.

`users.json` keeps the name and the time in `deleted` ([[src/auth/users.rs#UserStore#delete_user]]), and a token of that name from that second or before is refused, like one from before a disable. Names are never taken off the list. Someone deleted with `amoeba-admin` before this version is not on it: what they still hold must be revoked by hand once ([docs/auth.md](../docs/auth.md)).

`amoeba-admin` cannot reach the running gateway, so the gateway looks every 2 seconds whether the file changed ([[src/state.rs#AppState#spawn_users_file_follower]]). A file it cannot read changes nothing until it can.

### Deleted on the server

After `amoeba-admin delete-user`, all of the user's tokens are refused within seconds and after a restart, and their connections cannot be refreshed. Other people's sessions and service tokens keep working.

### Deleted in the console

`DELETE /admin/users/<name>` does the same at once, and the user's sign-in token stays refused after a restart.

### Changed on the server

A new password or other roles set with `amoeba-admin update-user` end the user's sign-ins, personal tokens and connections: it writes `tokens_valid_after` ([[src/auth/users.rs#User#end_tokens]]). A new organization alone ends nothing.

New roles are stricter here than in the console, which keeps the connections ([[users#Safety rules#Changes end sign-ins]]).

### A new user of the same name

Someone created under a deleted user's name, on the server or in the console, gets none of the old tokens or connections back, nor one from a code the old user's AI app had not redeemed. What they get themselves works.

If the old user was disabled and then deleted with `amoeba-admin`, the running gateway still refuses the name until an admin enables it or the gateway restarts.

### No new token in the last seconds

Until the gateway notices, an ended token still does what it could before, but it makes no personal token: that would outlive it, so [[src/routing/auth.rs#issue_mcp_token]] asks the file first. If the file cannot be read, it answers 503.

What an admin does in those seconds stays, like what they did before: a user they create or a service token they issue does not end with them.

### Not in JWKS mode

There the identity provider has the users, so a `users.json` left from before ends none of its tokens, except those of someone disabled in it.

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

Before refreshing an AI app connection of an IdP user, Amoeba refreshes that user's IdP token; a refusal (disabled, deleted, signed out) ends the connection and the person's other access.

The IdP's refresh token is kept in `idp_sessions.json` ([[src/auth/idp_sessions.rs#IdpSessions]], owner-only). The check runs before Amoeba's own refresh token is used up ([[src/oauth/grants.rs#GrantStore#peek]]), so an IdP outage answers 503 `temporarily_unavailable` and the app retries with the same token. A good answer is reused for 50 seconds. A refusal with `invalid_grant` disables the user at once, as the check on a timer would ([[users#People who left]]); a refusal of Amoeba's own request, or of everyone while a Keycloak realm is disabled, answers 503 like an outage; any other ends only the connection.

## People who left

At startup and every `[auth] leaver_check_minutes` (15 by default), Amoeba asks the identity providers whether the people who sign in with them are still active, and ends all access of those who are not.

[[src/lifecycle/leaver.rs#sweep]] refreshes the IdP token of each enabled user linked to an IdP ([[src/auth/providers.rs#Providers#check_active]]), at most four at a time per provider. Only `invalid_grant` ends access, by [[src/state.rs#AppState#disable_leaver]], with the reason `idp_refused` in `users.json`. With 0 there is no timer and no check at startup, but a refusal when an AI app connection is refreshed still ends all of the person's access ([[users#Identity providers]]).

A good answer is reused for 50 seconds, so access ends at most 50 seconds later than the interval, plus the time the check takes to reach the person. Measured with a mock provider that takes 200 ms to answer and sends no ID token: 2.7 s for 50 people, 10.3 s for 200 and 25.7 s for 500. So it is within `leaver_check_minutes` + 1 minute for 50 people, just over it for 200, and about 76 seconds over the interval for 500. A provider that does not answer takes longer, ten seconds per request.

`invalid_grant` says that the IdP no longer honours the person's last sign-in, not why: the account is disabled or deleted, or its sessions were ended or expired, for example by an admin's "Sign out", by the person changing their password and signing out other devices, or by restoring an old backup. In Keycloak, a password reset by an admin ends no session, so it ends no access here. So whoever the IdP still accepts gets their account back by signing in. Their AI app connections and personal tokens do not come back; they make new ones. A provider whose `scopes` are set by hand needs `offline_access` among them (Google does not), or its people lose access whenever their browser session at the IdP ends.

A leaver's service tokens and deployed apps are not touched. Roles are read from the IdP at each check too, as at each connection refresh.

### Every credential ends

A leaver's console, personal, delegated and OAuth tokens are refused after the next check, also after a restart. Colleagues from the same IdP, local users and service tokens keep working.

### Signing in again restores the account

Once the IdP accepts them again, signing in, on the console or an AI app's consent page, enables the same account and the new token works at once. No token or connection from before comes back.

[[src/state.rs#AppState#restore_returned]] moves the cutoff to now and waits for the next second, since a token from the cutoff's own second is refused ([[users#Disabling a user#Token age decides after an enable]]).

### An outage ends no one's access

When the IdP cannot be reached, or answers 5xx or 429, everyone keeps their access and is asked about again at the next check.

### A silent provider delays no other

Each provider is checked on a timer of its own, so people of one that hangs do not hold up the check of another's. Its metadata, if not read yet, is asked for once per check, not once per person.

### A refusal of Amoeba itself ends no one's access

A wrong or expired client secret (`invalid_client`), other refusals of Amoeba's own request, a disabled Keycloak realm (`access_denied`) and a refusal without an error code count as an outage, also when a connection is refreshed.

### Users who cannot be checked keep access

A user without a stored IdP token, or whom the IdP only asks to sign in again (`interaction_required`), is left alone. The log names them when that list changes.

### The last admin is kept

A check never disables the last enabled admin, so the gateway stays manageable. It logs an error each time, and ends their access once there is another admin.

### Only an admin ends an admin's disable

Signing in never undoes an admin's disable, not even when the check had stopped the person first or the admin's disable could not be saved.

### An admin's unsaved disable is kept too

When an admin disables someone the check had already stopped, but `users.json` cannot be written, the admin gets a 500. Until a restart, signing in does not end it, though the file still names the check ([[src/auth/revocation.rs#UserCutoff]]).

### An assertion brings no one back

An ID-JAG assertion for a leaver gets no token and does not enable the account; only the person's own sign-in does.

### A sign-in during a check wins

A refusal counts only while the refused IdP token is the stored one. Someone who signs in while they are being disabled ends up enabled, with a working token and the new IdP token.

### A disable that cannot be saved is repeated

The check writes `users.json` first. If that fails nothing changes and the next check tries again, unlike a disable by an admin ([[users#Disabling a user#A failed save still stops the user]]).

### The next check asks again

A good answer is forgotten well before the shortest interval, a minute, is over. So someone who leaves right after a check is found by the next one, not the one after.

### The check repeats until turned off

It runs at startup and then at every interval for as long as the gateway runs. With 0 the IdP is asked only before a connection is refreshed, and a refusal then ends the person's access all the same.

## Changes from two processes

The gateway and `amoeba-admin` take the same lock before they read `users.json` and keep it until they saved ([[src/auth/users.rs#UsersFileLock]]), so neither undoes the other's change.

It is an advisory lock on the directory holding `users.json`; the system frees it when the holder ends. The gateway takes its own lock first, then this one ([[src/routing/admin.rs#lock_users]]). Not covered: editing the file by hand, `amoeba-admin restore` (stop the gateway first), and an `amoeba-admin` from before the lock. The directory must be on a file system that supports `flock` on directories, or user changes are refused.

### A CLI change and a disable are both kept

A disable that arrives while the CLI is between reading and writing waits for it, then applies on top, so both changes are in the file and the user stays disabled after a restart.

### Many changes at once are all kept

Twelve disables in the gateway and twelve CLI updates of the same users run together, and every one of them is in the file afterwards.

### A held lock times out

After 5 seconds a change is refused and `users.json` is untouched. A disable still stops the user in memory and answers 500 with `saved: false`; a retry saves it. Waiting blocks no other request, and queued changes give up together.

### A dead holder does not keep the lock

When `amoeba-admin` is killed in the middle of a change, its lock is gone at once and the next change is saved.
