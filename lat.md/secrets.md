# Secrets

How an app's secrets get from the installer to the running service without being stored in its config or package.

Install-time handling lives in [[src/apps/manager.rs#AppManager#install]]. Request-time injection is covered in [[gateway#Upstream credentials]].

## Declaring secrets

A secret exists only if the app manifest declares it under `schema.secrets`. Each entry says whether it is required and how it is delivered (`inject`).

`inject: env` (default) puts the value in the container environment at start through `env_from_secret`. `inject: proxy` keeps it on the gateway and sends it as `X-Amoeba-Secret-<key>` on every request through `header_from_secret`. Mapping is done by [[src/apps/manager.rs#build_service_config]].

The value comes from the `values.secrets` field of the install request, or from an age-encrypted file in the package (`file`) decrypted with `AMOEBA_AGE_SECRET_KEY`. A supplied value wins over the file.

## Gateway credential from a secret

An app that requires auth on every request gets it from one declared secret, used twice: the container receives it, and the gateway sends it upstream.

The manifest's `upstream_auth: {type, secret, header_name?}` names a key in `schema.secrets`. Install checks the key is declared and the type is `bearer_static` or `custom_header` (which needs `header_name`). [[src/apps/manager.rs#build_service_config]] writes `upstream_auth.token_secret = "<app>/<key>"`, and the proxy reads that file per request. Callers still authenticate to Amoeba with their own JWT and never see the token.

`examples/app-packages/obscura` uses this: Obscura 0.2.3+ exits at start unless `OBSCURA_MCP_TOKEN` (32+ bytes) is set, then requires `Authorization: Bearer` on every MCP call. The secret is declared with `inject: env` and a `^.{32,}$` pattern, and compose passes it through with `environment: [OBSCURA_MCP_TOKEN]`.

## Storage

Each value is written to `<config dir>/secrets/<app>/<key>` with mode `0600`. The catalog stores only the `"<app>/<key>"` reference, never the value. With an encryption key, the file holds the value encrypted ([[secrets#Encryption at rest]]).

Uninstall removes the app's secrets directory. The driver reads the files when it starts the container; the proxy reads them on each request.

## Encryption at rest

With `AMOEBA_ENCRYPTION_KEY_FILE` set, as in every Compose file, apps' secrets and the identity providers' refresh tokens are encrypted on disk with a key kept outside the state directory.

[[src/sealed.rs#prepare]] runs before the gateway reads any of them. On a first start it makes the key in the `amoeba-key` volume, which is not in a backup or in `docker inspect`. In a container it refuses a folder that is not a mount, since the key would be lost with the container. Each value is sealed with XChaCha20-Poly1305 for its own name ([[src/sealed.rs#KeyRing#seal]]), so a file copied to another app does not open there.

It protects a stolen backup, disk image or state volume. It does not stop root on the host or a stolen admin sign-in. Tokens Amoeba issues are not stored at all, or as a hash. The signing secret of the quick start, `config.toml` and files of compose apps are not encrypted. An older gateway cannot read encrypted keys: go back by restoring the backup from before the upgrade.

Without the variable nothing changes, and the gateway and doctor warn. That is what an install keeps that upgrades the image but not its Compose file.

### Existing installs

Plain files are encrypted at the first start with a key. Each new file is read back and opened before it replaces the old one; the next start changes nothing.

### A missing or wrong key

The gateway does not start when a saved key does not open, says to put the recovery copy back, and changes nothing. It never makes a new key beside encrypted files. `--check-config` and doctor check the same.

`amoeba-admin encryption-key` prints the key for the recovery copy and `--set` writes one back where there is none. Backup and restore say when a backup needs it.

### Replacing the encryption key

Every value names the key it was made with. A new key on the first line of the key file takes over at the next start; the old line can go after that.

## Replacing an app

A replaced app starts with only the secrets of that install. The old ones are deleted, because the new version may be another image.

[[src/apps/manager.rs#replace_secrets]] runs for every install with `replace: true`, an upgrade of the same app and one that takes an external service's name included. An upgrade therefore gives its secrets again.

### Old keys are never reused

A secret the new install does not give is removed from disk, and an `upstream_auth` whose secret has no value is refused, so a key entered for one image is never sent to another.

### A refused install keeps the keys

New values wait in a folder of their own until every check has passed and the catalog is written. An install refused before that leaves the running app's secrets as they were.

## Install-time validation

Install rejects a secret it cannot place safely, before anything is written to disk.

- A declared secret name must match `[A-Za-z0-9_][A-Za-z0-9_.-]*` ([[src/apps/manager.rs#is_safe_secret_key]]). The name becomes a file name, so separators or a leading dot could escape the app's directory.
- Every key in `values.secrets` must be declared. An undeclared value would be written under a caller-chosen name and never injected.
- Required secrets must be present, and a `validation_pattern` must match.

Checks run in [[src/apps/manager.rs#validate_manifest]] and [[src/apps/manager.rs#validate_values]].

## Console deploy

The web console's deploy form builds a real app package so that rows marked as secret reach the service as `inject: env` secrets.

[[web/src/lib/deployPackage.ts#buildDeployForm]] writes a `.zip` containing `amoeba.yaml` (JSON, which is valid YAML) that declares every env var and secret row, and sends the values as the multipart `values` field. Secret values never appear in the package. Row names must be valid env var names.

`tests/fixtures/console-deploy.zip` is a package produced by that code; the Rust test installs it so a change on either side that breaks the contract fails. Regenerate it if the manifest shape changes.
