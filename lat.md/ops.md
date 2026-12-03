# Ops

Operator commands in `amoeba-admin` for running a gateway for real: encrypted backups of its state and a setup check a reviewer would run.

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

Doctor warns when the gateway can use the raw Docker socket, which is root on the host, and points to `docker-compose.hardened.yml`. A `DOCKER_HOST` over TCP (a socket proxy) passes.

### Docker version skew

Doctor warns when the Docker CLI's API version is newer than the engine's, since the CLI then refuses commands the gateway runs; it reads `docker version`.

### Certificate cache

With a domain, doctor reads the cached certificate's expiry: missing or under 14 days is a warning, expired is a failure.
