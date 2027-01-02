---
lat:
  require-code-mention: true
---
# Lockdown

After a break-in, one action ends every token and stops all traffic, and a checklist leads through renewing each saved key at its vendor. Deleting keys here would not help: a copied key works until the vendor revokes it.

[[src/lockdown.rs]] keeps the state in `lockdown.json`. An admin starts it in the console's Keys page (`POST /admin/lockdown`) or on the server (`amoeba-admin lockdown`); both take effect at once, without any approval. Someone with root on the server can undo it, so disconnect the server first if that may be the case.

Nothing is deleted that cannot be made again: apps, files and saved keys stay, so an intruder cannot use it to destroy data. Renewing keys through an approval in AptiWise is not built yet.

## Every token ends

A lockdown changes the key that signs tokens, refuses every token issued up to then, and removes stored AI app connections, personal tokens and identity provider sessions.

The configured secret stays as it is: a random value in `lockdown.json` is mixed into it ([[src/lockdown.rs#Record#signing_secret]]), so a stolen `AMOEBA_LOCAL_JWT_SECRET` signs nothing afterwards, also once unlocked. Tokens of an identity provider (JWKS mode) are refused by their issue time. The gateway restarts to apply this, with exit code 75, which also closes open streams and WebSockets; Compose starts it again. At that start it stops every app; the start-up readiness probes wait for the unlock before starting them again ([[src/apps/manager.rs#spawn_readiness_probe]]).

## What stays open

Signing in, the saved keys and the console's files answer; everything else gets 503 `locked_down`, before any token is read. See [[src/routing/lockdown.rs#guard]].

## Renewing a key

`PUT /admin/keys/<app>/<key>` saves a new value over an existing key, in a lockdown or any other time. It needs a console sign-in of the last 10 minutes, and never shows a value.

The value that is saved already is refused, since it would only look like a renewal. An app that gets the key in its environment restarts on its next request; one sent in a header is used at once. Who renewed which key is logged and kept in the checklist, and the ledger records `key.renew`. A key the vendor revoked and nothing needs is ticked off with `POST …/revoked`.

## Unlocking

Only `amoeba-admin unlock` on the server opens the gateway again, so a stolen admin session cannot. It is refused while a saved key is neither renewed nor marked as revoked, unless `--force` is given.

## From start to end

A test runs the real gateway and `amoeba-admin` through it: tokens from before are refused, apps and the rest of the admin API are closed, both keys are dealt with, and only then the server opens it.

## Decoy key

`admin-token`, next to the other state files, looks like an admin's token but is signed with a key that was thrown away. Nobody should ever use it, so a use means someone has read the gateway's files.

A request with it gets the 401 any bad token gets, is logged as an error, and is posted to `AMOEBA_ALERT_WEBHOOK_URL` at most once a minute, with the address and path. `AMOEBA_DECOY_LOCKDOWN=1` also starts a lockdown; it is off by default, because whoever finds the decoy could stop the gateway with it on purpose.

### Use

The alert arrives with the caller's address and without the token, and the gateway goes on working unless the lockdown was asked for.
