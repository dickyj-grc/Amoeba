# Ops

Operator commands in `amoeba-admin` for running a gateway for real: encrypted backups of its state, a setup check a reviewer would run, and safe upgrades.

## Backup and restore

`amoeba-admin backup <file|->` zips the whole state directory (`/etc/amoeba`) and encrypts it with age; `restore` puts it back. Users, catalog, tools, OAuth grants, secrets, app files and data, and certificates come back; `cache/` is skipped.

[[src/ops/backup.rs#create]] always encrypts: a scrypt passphrase (`AMOEBA_BACKUP_PASSPHRASE` or `--passphrase-file`, at least 12 characters, never a command-line argument) or an age public key (`--recipient age1…`, restored with `--identity`). Files keep their permissions, and the output file is left out of its own backup. `-` writes to stdout, so `docker exec amoeba amoeba-admin backup - > amoeba.age` works from the host. [[src/ops/backup.rs#restore]] refuses an archive without its `AMOEBA_BACKUP` marker, any path that would leave the directory, and a non-empty directory unless `--force`.

### Round trip

A backup restored into an empty directory gives back every file with the same content and permissions.

### Unreadable without the key

The backup holds no plaintext, and a wrong passphrase or another age key cannot open it.

## Doctor

`amoeba-admin doctor` checks a setup without starting the gateway, prints one line per check (`ok`, `warn`, `FAIL`), and exits 1 on any failure.

[[src/ops/doctor.rs#run]] checks that the config loads, the signing secret exists and is at least 32 bytes, nothing in the state directory is world-readable (files in directories others cannot enter are fine), how the gateway reaches Docker, the Docker Engine (`--no-docker` skips it), and with a domain the cached certificate.

### Raw socket warning

Doctor warns when the gateway can use the raw Docker socket, which is root on the host, and points to `docker-compose.hardened.yml`.

A `DOCKER_HOST` over TCP (a socket proxy) passes by address; by name it is a warning, since a container could answer to the name.

### Docker version skew

Doctor warns when the Docker CLI's API version is newer than the engine's, since the CLI then refuses commands the gateway runs; it reads `docker version`.

### Certificate cache

With a domain, doctor reads the cached certificate's expiry: missing or under 14 days is a warning, expired is a failure.

## Signing secret

In local JWT mode the gateway starts only with a signing secret nobody else can know or guess, since whoever has it can sign in as any user with any role.

[[src/config/settings.rs#check_signing_secret]] is used at start, by `amoeba --check-config` and by `amoeba-admin doctor`. An upgrade with a weak secret therefore stops at the config check, before anything is switched. `.env.example` leaves the value empty, which `docker-compose.yml` refuses too.

### Weak secrets are refused

The placeholders of old example files and anything under 32 bytes are refused with the way to make a good one; the error never repeats the secret.

## Upgrade

`amoeba-admin upgrade` checks the config against the new version, backs up, switches, and waits for `/readyz`; if the new gateway is not ready in time it puts the old version and state back on its own.

[[src/ops/upgrade/mod.rs#run]] holds the order and the decisions and reaches the install only through the `Platform` trait (current, check_config, backup, switch, healthy, rollback, sleep), so tests drive it without Docker. Exit 0 means upgraded; 1 means refused, rolled back, or the rollback failed too.

The order: inspect what runs, run the target's `amoeba --check-config`, write an encrypted backup ([[ops#Backup and restore]]), switch, then poll the health URL (default `http://127.0.0.1:8080/readyz`, see [[ops#Upgrade#Readiness probe]]) every 2 s for up to `--timeout` (120 s). Three healthy probes in a row are needed, so a gateway in a crash loop that answers once does not count. A failed switch or health wait rolls back, then health is polled again and the report says whether the old version is healthy.

The backup is always encrypted: `AMOEBA_BACKUP_PASSPHRASE` or `--passphrase-file`, or `--recipient` together with `--identity`, since a rollback must open it again. Restore overwrites every file in the backup but leaves files the new version added.

### Install modes

Two installs exist and both are supported: Docker Compose from `scripts/install.sh`, and the binaries from `scripts/install-binaries.sh` under the operator's own service manager.

**Compose** ([[src/ops/upgrade/compose.rs#Compose]]): `amoeba-admin upgrade <tag>` on the host, reading `/opt/amoeba` (`--compose-dir`) and container `amoeba`. It pulls `<repo>:<tag>`, runs `--check-config` in a throwaway container with `--volumes-from amoeba:ro` and the running container's environment (an owner-only `--env-file`), backs up with `docker exec … amoeba-admin backup -` into `/opt/amoeba/backups`, sets `AMOEBA_VERSION` in `.env` and runs `docker compose up -d`. The child processes never inherit the shell's `AMOEBA_VERSION`, so `.env` wins.

**Binary** ([[src/ops/upgrade/binary.rs#Binary]]): `amoeba-admin upgrade --binary <new amoeba> --restart-cmd '<cmd>'`. Amoeba ships no unit file, so the operator names the restart (and optional `--stop-cmd`) command. The installed binary (`--installed`, default `/usr/local/bin/amoeba`) is kept as `<path>.previous` and replaced by rename; the backup goes to `/var/backups/amoeba`. `--env-file` passes the service's `KEY=value` file to the check.

### Gateway check flag

`amoeba --check-config` loads the config and the state it names the way a start would, prints one line per check and exits 0, or prints `config error` and exits 1; it opens no ports and writes nothing.

[[src/ops/check_config.rs#check_loaded]] checks the signing secret ([[ops#Signing secret]]), and parses the users file and service catalog when they exist. With bootstrap on and no secret yet, a stand-in is used, so a read-only state volume works. Unknown arguments to `amoeba` exit 2, so an old binary that would just start serving is caught by the upgrade's 30–60 s timeout instead.

### Config check

When the target version refuses the current config, the upgrade stops before the backup and the switch, and the error says nothing was changed.

### Healthy upgrade

A target that passes the check and answers three probes in a row is kept; the calls are exactly current, check, backup, switch.

### Rollback on a failed health check

A new version that never gets healthy within the timeout is rolled back with the backup just taken, after waiting exactly the timeout, and the old version's health is checked again.

### Compose rollback

The Compose rollback re-tags the old image ID with its old tag, writes `.env` back, stops the container, restores the backup over stdin with the old image's `amoeba-admin restore - --force`, and recreates the container.

### Binary rollback

With real files, a new binary that fails its health check is replaced by the previous one, the state it changed is restored from the backup, and the old binary answers healthy again.

### Readiness probe

The upgrade waits for `/readyz`, not `/healthz`: a gateway that answers but cannot serve (catalog not loading, no JWKS keys, Docker not answering when used) is not kept. `--health-url` still overrides it.

[[src/ops/upgrade/shell.rs#HttpProbe]] counts only a 2xx answer within 3 s. Tests against a local scripted server: 200 passes, 503 fails, a 1 s answer passes, no answer in 3 s fails, a closed port fails; an upgrade whose `/readyz` turns 200 after two 503s is kept, one that stays 503 is rolled back. Backup, switch and rollback are unchanged. Only the gateway is upgraded here; app upgrades are [[ledger#Application lifecycle events#Installs and upgrades]].
